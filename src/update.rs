//! `ompwire update`: stable by default, `--edge` for the tip of main.
//!
//! There is no venv any more, so which installer owns the command decides how an update happens:
//! a cargo checkout pulls and rebuilds, `cargo install` reinstalls from the tag, and an installed
//! release asset is replaced in place after the new binary proves it runs.

use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use serde_json::Value;

pub const REPO: &str = "pandudpn/ompwire";
/// The git remote, without the PEP 508 `git+` prefix: this one is handed to `git` itself.
pub const GIT_URL: &str = "https://github.com/pandudpn/ompwire.git";
pub const PACKAGE: &str = "ompwire";
pub const STABLE: &str = "stable";
pub const EDGE: &str = "edge";

pub const CHECKOUT: &str = "checkout";
pub const CARGO: &str = "cargo";
pub const BINARY: &str = "binary";

/// The version of the code that is running.
pub fn current_version() -> String {
    crate::VERSION.to_string()
}

pub fn current_commit() -> String {
    git_commit_in(&checkout_root()).unwrap_or_default()
}

fn git_commit_in(root: &Path) -> Option<String> {
    let git = which::which("git").ok()?;
    let output = Command::new(git)
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string()).filter(|line| !line.is_empty())
}

/// What the cards name as this ompwire: "0.17.1 - 0e92632", or the bare version when the code
/// does not run from a git checkout. Read once: a checkout that moves later does not change the
/// code this process loaded.
pub fn running_version() -> String {
    static RUNNING: LazyLock<String> = LazyLock::new(|| {
        let commit = current_commit();
        if commit.is_empty() {
            current_version()
        } else {
            format!("{} - {commit}", current_version())
        }
    });
    RUNNING.clone()
}

/// Where the source tree of this build is, when it has one.
pub fn checkout_root() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    for ancestor in exe.ancestors().skip(1) {
        if ancestor.join(".git").exists() {
            return ancestor.to_path_buf();
        }
    }
    exe.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn semver_key(name: &str) -> Vec<i64> {
    name.trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<i64>().unwrap_or(0))
        .collect()
}

fn newest(tags: &[String]) -> Option<String> {
    let mut best: Option<&String> = None;
    for tag in tags {
        if best
            .map(|current| semver_key(tag) > semver_key(current))
            .unwrap_or(true)
        {
            best = Some(tag);
        }
    }
    best.cloned()
}

fn gh_api_with(gh: Option<PathBuf>, path: &str) -> Option<Value> {
    let gh = gh?;
    let output = Command::new(gh)
        .args(["api", &format!("repos/{REPO}/{path}")])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// GitHub API through the authenticated gh CLI; the repo is private, so plain HTTP answers 404
/// and an anonymous client cannot tell that from a missing tag.
pub fn gh_api(path: &str) -> Option<Value> {
    gh_api_with(which::which("gh").ok(), path)
}

pub fn remote_tags_with(git: Option<PathBuf>) -> Vec<String> {
    let Some(git) = git else { return Vec::new() };
    let output = Command::new(git)
        .args(["ls-remote", "--tags", GIT_URL])
        .stdin(Stdio::null())
        .output()
        .ok();
    let Some(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            line.split("refs/tags/")
                .nth(1)
                .map(|tail| tail.trim().to_string())
        })
        .filter(|name| !name.is_empty() && !name.ends_with("^{}"))
        .collect()
}

/// Tags straight from git, so a private repo needs no API token.
pub fn remote_tags() -> Vec<String> {
    remote_tags_with(which::which("git").ok())
}

fn stable_from(release: Option<Value>, tags: Vec<String>) -> (String, String) {
    if let Some(release) = release.as_ref().and_then(Value::as_object)
        && let Some(tag) = release
            .get("tag_name")
            .and_then(Value::as_str)
            .filter(|tag| !tag.is_empty())
    {
        let name = release
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(tag);
        return (tag.to_string(), name.to_string());
    }
    match newest(&tags) {
        Some(best) => (best.clone(), format!("tag {best}")),
        None => (
            "main".to_string(),
            "no release or tag found, falling back to main".to_string(),
        ),
    }
}

/// (ref, description) for the newest release tag.
pub fn latest_stable() -> (String, String) {
    latest_stable_with(gh_api("releases/latest"), remote_tags())
}

pub fn latest_stable_with(release: Option<Value>, tags: Vec<String>) -> (String, String) {
    stable_from(release, tags)
}

fn edge_from(commit: Option<Value>) -> (String, String) {
    let commit = commit.as_ref().and_then(Value::as_object);
    let Some(sha) = commit
        .and_then(|data| data.get("sha"))
        .and_then(Value::as_str)
    else {
        return ("main".to_string(), "main".to_string());
    };
    let short: String = sha.chars().take(7).collect();
    let message = commit
        .and_then(|data| data.get("commit"))
        .and_then(|data| data.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let first = message.lines().next().unwrap_or("");
    (
        "main".to_string(),
        format!("main @ {short} · {first}").trim().to_string(),
    )
}

pub fn latest_edge() -> (String, String) {
    edge_from(gh_api("commits/main"))
}

pub fn latest_edge_with(commit: Option<Value>) -> (String, String) {
    edge_from(commit)
}

fn newest_release_from(releases: Option<Value>, tags: Vec<String>) -> (String, String) {
    let list = releases.as_ref().and_then(Value::as_array);
    if let Some(list) = list {
        for release in list {
            let Some(release) = release.as_object() else {
                continue;
            };
            let Some(tag) = release
                .get("tag_name")
                .and_then(Value::as_str)
                .filter(|tag| !tag.is_empty())
            else {
                continue;
            };
            let name = release
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(tag);
            return (tag.to_string(), name.to_string());
        }
    }
    stable_from(None, tags)
}

/// The newest release that includes prereleases: what a binary install's `--edge` can install.
pub fn latest_prerelease() -> (String, String) {
    latest_prerelease_with(gh_api("releases?per_page=20"), remote_tags())
}

pub fn latest_prerelease_with(releases: Option<Value>, tags: Vec<String>) -> (String, String) {
    newest_release_from(releases, tags)
}

/// Which of the three install shapes owns this executable.
///
/// A checkout is recognised by the `.git` above its `target/` directory, `cargo install` by
/// cargo's bin directory, and everything else is a release asset someone put on their PATH.
pub fn mode_of(exe: &Path) -> String {
    let relative_target = exe.ancestors().skip(1).find_map(|ancestor| {
        let target = ancestor.join("target");
        if exe.starts_with(&target) && ancestor.join(".git").exists() {
            Some(())
        } else {
            None
        }
    });
    if relative_target.is_some() {
        return CHECKOUT.to_string();
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".cargo"));
    if exe.parent() == Some(cargo_home.join("bin").as_path()) {
        return CARGO.to_string();
    }
    BINARY.to_string()
}

/// Which tool manager owns the `ompwire` command.
pub fn install_mode() -> String {
    match std::env::current_exe() {
        Ok(exe) => mode_of(&exe),
        Err(_) => BINARY.to_string(),
    }
}

/// The command that installs another ref in this install shape, or none when the shape has a
/// better route than "run this".
pub fn command_for(mode: &str, reference: &str) -> Vec<String> {
    if mode != CARGO {
        return Vec::new();
    }
    let selector = if reference == "main" {
        vec!["--branch".to_string(), "main".to_string()]
    } else {
        vec!["--tag".to_string(), reference.to_string()]
    };
    let mut command = vec![
        "cargo".to_string(),
        "install".to_string(),
        "--force".to_string(),
        "--git".to_string(),
        GIT_URL.to_string(),
    ];
    command.extend(selector);
    command.push(PACKAGE.to_string());
    command
}

/// The target triple release.yml builds for this machine, `None` where no asset exists.
pub fn asset_target() -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    if cfg!(target_arch = "x86_64") {
        Some("x86_64-unknown-linux-musl")
    } else if cfg!(target_arch = "aarch64") {
        Some("aarch64-unknown-linux-musl")
    } else {
        None
    }
}

/// The release tarball for `tag` on this machine, the name install.sh downloads.
pub fn asset_name(tag: &str) -> String {
    let version = tag.trim_start_matches('v');
    let target = asset_target().unwrap_or("unsupported");
    format!("ompwire-{version}-{target}.tar.gz")
}

fn release_url(tag: &str, file: &str) -> String {
    format!("https://github.com/{REPO}/releases/download/{tag}/{file}")
}

pub fn asset_url(tag: &str) -> String {
    release_url(tag, &asset_name(tag))
}

/// The hash SHA256SUMS lists for `name`; the release writes "hash  name", a local build "./name".
pub fn listed_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name || file == format!("./{name}")).then(|| hash.trim().to_lowercase())
    })
}

/// One release file into `dest`: `gh` when present (it carries auth), else curl.
fn download(tag: &str, file: &str, dest: &Path) -> Result<(), String> {
    let output = match which::which("gh") {
        Ok(gh) => Command::new(gh)
            .args([
                "release",
                "download",
                tag,
                "--repo",
                REPO,
                "--clobber",
                "--pattern",
                file,
                "--output",
            ])
            .arg(dest)
            .stdin(Stdio::null())
            .output(),
        Err(_) => {
            let mut curl = Command::new("curl");
            curl.arg("-fsSL");
            let token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
            if !token.is_empty() {
                curl.args(["-H", &format!("Authorization: Bearer {token}")]);
            }
            curl.arg("-o")
                .arg(dest)
                .arg(release_url(tag, file))
                .stdin(Stdio::null())
                .output()
        }
    }
    .map_err(|exc| exc.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "download of {file} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn sha256_of(path: &Path) -> Result<String, String> {
    for (tool, args) in [("sha256sum", vec![]), ("shasum", vec!["-a", "256"])] {
        let Ok(found) = which::which(tool) else {
            continue;
        };
        let output = Command::new(found)
            .args(&args)
            .arg(path)
            .output()
            .map_err(|exc| exc.to_string())?;
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            return text
                .split_whitespace()
                .next()
                .map(str::to_lowercase)
                .ok_or_else(|| "empty checksum".into());
        }
    }
    Err("no sha256sum or shasum available to verify the download".into())
}

/// Download the tarball and SHA256SUMS, refuse a mismatch, unpack, prove the binary runs as
/// ompwire, then rename it over `current`. A half-written or unverified binary never lands.
fn fetch_verify_install(tag: &str, asset: &str, work: &Path, current: &Path) -> Result<(), String> {
    let tarball = work.join(asset);
    let sums = work.join("SHA256SUMS");
    download(tag, asset, &tarball)?;
    download(tag, "SHA256SUMS", &sums)?;
    let listed = std::fs::read_to_string(&sums).map_err(|exc| exc.to_string())?;
    let wanted = listed_hash(&listed, asset)
        .ok_or_else(|| format!("{asset} is not listed in SHA256SUMS"))?;
    let got = sha256_of(&tarball)?;
    if got != wanted {
        return Err(format!(
            "{asset} does not match SHA256SUMS (got {got}, listed {wanted})"
        ));
    }
    let unpack = work.join("unpack");
    std::fs::create_dir_all(&unpack).map_err(|exc| exc.to_string())?;
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&unpack)
        .stdin(Stdio::null())
        .status()
        .map_err(|exc| exc.to_string())?;
    if !status.success() {
        return Err(format!("could not unpack {asset}"));
    }
    let binary = find_binary(&unpack).ok_or_else(|| format!("{asset} holds no ompwire binary"))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755));
    }
    // a download that cannot name itself is not the binary this process is
    let runs = Command::new(&binary)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("ompwire"))
        .unwrap_or(false);
    if !runs {
        return Err(format!("{} does not run as ompwire", binary.display()));
    }
    let staged = current.with_file_name(format!(".ompwire.new-{}", std::process::id()));
    std::fs::copy(&binary, &staged).map_err(|exc| exc.to_string())?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&staged, current).map_err(|exc| {
        let _ = std::fs::remove_file(&staged);
        format!("could not replace {}: {exc}", current.display())
    })
}

fn find_binary(dir: &Path) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_binary(&path) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|n| n == "ompwire") {
            return Some(path);
        }
    }
    None
}

pub fn serving_processes() -> Vec<(i32, String)> {
    crate::uninstall::running_serves()
}

fn systemd_active(unit: &str) -> bool {
    if !crate::paths::systemd_allowed() {
        return false;
    }
    let Ok(output) = Command::new("systemctl")
        .args(["--user", "is-active", unit])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&output.stdout).trim() == "active"
}

/// Every gateway unit that is running, so an update restarts all of them.
pub fn active_units() -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    let Ok(items) = crate::gateways::load() else {
        return units;
    };
    for item in items {
        let name = format!("ompwire-{}", item.name);
        if !units.contains(&name) && systemd_active(&name) {
            units.push(name);
        }
    }
    units
}

pub fn argv_of(pid: i32) -> Vec<String> {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    raw.split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect()
}

pub fn cwd_of(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The command to respawn.
///
/// A shell wrapper (`zsh -lic ... | tee`) is not what should come back: respawning it would
/// stack a second tee. The interpreter line that actually runs the transport is.
pub fn transport_command(argv: &[String], command: &str) -> Vec<String> {
    let Some(first) = argv.first() else {
        return Vec::new();
    };
    let name = Path::new(first)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    if name.contains("python") {
        return argv.to_vec();
    }
    for (index, part) in argv.iter().enumerate() {
        if !part.ends_with("ompwire") {
            continue;
        }
        let rest = &argv[index + 1..];
        let transport =
            (rest.len() >= 2 && rest[0] == "gateway" && (rest[1] == "_run" || rest[1] == "run"))
                || (rest.first().map(|arg| arg == "serve").unwrap_or(false));
        if transport {
            return argv[index..].to_vec();
        }
    }
    // a process started before this change may still be spelled `serve` or `gateway run`
    let old = ["gateway _run", "gateway run", "-m ompwire", " serve"];
    if old.iter().any(|spelling| command.contains(spelling)) {
        argv.to_vec()
    } else {
        Vec::new()
    }
}

type SpawnFn = Box<dyn Fn(&[String], Option<&Path>, Option<&Path>) -> Result<i32, String>>;
type RestartUnitFn = Box<dyn Fn(&str) -> Result<(), String>>;

/// What a respawn needs from the machine; a test replaces all of it.
pub struct Hooks {
    pub active_units: Box<dyn Fn() -> Vec<String>>,
    pub serves: Box<dyn Fn() -> Vec<(i32, String)>>,
    pub argv: Box<dyn Fn(i32) -> Vec<String>>,
    pub cwd: Box<dyn Fn(i32) -> Option<PathBuf>>,
    /// send a signal; false means the process is already gone
    pub kill: Box<dyn Fn(i32, i32) -> bool>,
    pub spawn: SpawnFn,
    pub log_file: Box<dyn Fn() -> String>,
    pub restart_unit: RestartUnitFn,
}

impl Default for Hooks {
    fn default() -> Hooks {
        Hooks {
            active_units: Box::new(active_units),
            serves: Box::new(serving_processes),
            argv: Box::new(argv_of),
            cwd: Box::new(cwd_of),
            kill: Box::new(|pid, signal| unsafe { libc::kill(pid, signal) == 0 }),
            spawn: Box::new(spawn_detached),
            log_file: Box::new(log_file),
            restart_unit: Box::new(|unit| {
                let output = Command::new("systemctl")
                    .args(["--user", "restart", unit])
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|exc| exc.to_string())?;
                if output.status.success() {
                    Ok(())
                } else {
                    Err(format!("exited {}", output.status.code().unwrap_or(-1)))
                }
            }),
        }
    }
}

fn log_file() -> String {
    crate::config::load_config(None)
        .map(|config| config.str("logging", "file", ""))
        .unwrap_or_default()
}

fn spawn_detached(argv: &[String], cwd: Option<&Path>, log: Option<&Path>) -> Result<i32, String> {
    let Some(program) = argv.first() else {
        return Err("nothing to run".to_string());
    };
    let mut command = Command::new(program);
    command.args(&argv[1..]).stdin(Stdio::null());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    match log {
        Some(path) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|exc| exc.to_string())?;
            command.stdout(Stdio::from(
                file.try_clone().map_err(|exc| exc.to_string())?,
            ));
            command.stderr(Stdio::from(file));
        }
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    // its own session: the transport outlives the shell that started the update
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map(|child| child.id() as i32)
        .map_err(|exc| exc.to_string())
}

/// Restart a running transport so an update actually takes effect.
pub fn restart_gateway(timeout: f64) -> String {
    restart_with(&Hooks::default(), timeout)
}

pub fn restart_with(hooks: &Hooks, timeout: f64) -> String {
    let units = (hooks.active_units)();
    if !units.is_empty() {
        let mut restarted: Vec<String> = Vec::new();
        for unit in units {
            match (hooks.restart_unit)(&unit) {
                Ok(()) => restarted.push(unit),
                Err(exc) if exc.starts_with("exited ") => {
                    return format!("systemd restart of {unit} {exc}");
                }
                Err(exc) => return format!("systemd restart of {unit} failed: {exc}"),
            }
        }
        return format!("restarted via systemd: {}", restarted.join(", "));
    }

    let serves = (hooks.serves)();
    if serves.is_empty() {
        return "no transport running, nothing to restart".to_string();
    }
    let target = (hooks.log_file)();
    let log_path = if target.is_empty() {
        None
    } else {
        Some(crate::paths::expand(&target))
    };

    let mut deepest = &serves[0];
    for serve in &serves {
        if (hooks.argv)(serve.0).len() > (hooks.argv)(deepest.0).len() {
            deepest = serve;
        }
    }
    let planned = transport_command(&(hooks.argv)(deepest.0), &deepest.1);

    for (pid, _command) in &serves {
        let _ = (hooks.kill)(*pid, 15);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout.max(0.0));
    for (pid, _command) in &serves {
        while std::time::Instant::now() < deadline {
            if !(hooks.kill)(*pid, 0) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    if planned.is_empty() {
        return "stopped the transport but could not tell how to start it again".to_string();
    }
    let cwd = (hooks.cwd)(deepest.0);
    match (hooks.spawn)(&planned, cwd.as_deref(), log_path.as_deref()) {
        Ok(pid) => format!("restarted (pid {pid})"),
        Err(exc) => format!("stopped the transport but respawn failed: {exc}"),
    }
}

/// How this install is updated: the machine-facing half of `run`.
pub trait System {
    fn install_mode(&self) -> String;
    fn latest_stable(&self) -> (String, String);
    fn latest_edge(&self) -> (String, String);
    fn latest_prerelease(&self) -> (String, String);
    fn current_commit(&self) -> String;
    fn command_for(&self, mode: &str, reference: &str) -> Vec<String>;
    fn run_command(&self, command: &[String]) -> Result<i32, String>;
    fn git_checkout(&self, reference: &str) -> Result<(), String>;
    fn install_binary(&self, tag: &str) -> Result<(), String>;
    fn restart_gateway(&self) -> String;
    fn checkout_root(&self) -> PathBuf;
}

pub struct Host;

impl System for Host {
    fn install_mode(&self) -> String {
        install_mode()
    }

    fn latest_stable(&self) -> (String, String) {
        latest_stable()
    }

    fn latest_edge(&self) -> (String, String) {
        latest_edge()
    }

    fn latest_prerelease(&self) -> (String, String) {
        latest_prerelease()
    }

    fn current_commit(&self) -> String {
        current_commit()
    }

    fn command_for(&self, mode: &str, reference: &str) -> Vec<String> {
        command_for(mode, reference)
    }

    fn run_command(&self, command: &[String]) -> Result<i32, String> {
        let Some(program) = command.first() else {
            return Ok(0);
        };
        let status = Command::new(program)
            .args(&command[1..])
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|exc| exc.to_string())?;
        Ok(status.code().unwrap_or(1))
    }

    fn git_checkout(&self, reference: &str) -> Result<(), String> {
        let root = checkout_root();
        for step in [vec!["fetch", "--tags"], vec!["checkout", reference]] {
            let status = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(&step)
                .stdin(Stdio::null())
                .status()
                .map_err(|exc| exc.to_string())?;
            if !status.success() {
                return Err(format!(
                    "git {} exited {}",
                    step.join(" "),
                    status.code().unwrap_or(1)
                ));
            }
        }
        Ok(())
    }

    fn install_binary(&self, tag: &str) -> Result<(), String> {
        if asset_target().is_none() {
            return Err("no release binary is built for this platform; use cargo install".into());
        }
        let current = std::env::current_exe().map_err(|exc| exc.to_string())?;
        let asset = asset_name(tag);
        // beside the binary, so the final rename stays on one filesystem
        let work = current.with_file_name(format!(".ompwire-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).map_err(|exc| exc.to_string())?;
        let result = fetch_verify_install(tag, &asset, &work, &current);
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    fn restart_gateway(&self) -> String {
        restart_gateway(20.0)
    }

    fn checkout_root(&self) -> PathBuf {
        checkout_root()
    }
}

/// What the command line asked for.
#[derive(Debug, Clone)]
pub struct Options {
    pub edge: bool,
    pub check: bool,
    pub force: bool,
    pub restart: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            edge: false,
            check: false,
            force: false,
            restart: true,
        }
    }
}

pub trait Console {
    fn say(&mut self, text: &str);
    fn fail(&mut self, text: &str);
    /// One line from the terminal, without its newline; `None` when there is nothing to read.
    fn input(&mut self, prompt: &str) -> Option<String>;
    fn tty(&self) -> bool;
}
pub struct Terminal;

impl Console for Terminal {
    fn say(&mut self, text: &str) {
        println!("{text}");
    }

    fn fail(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn input(&mut self, prompt: &str) -> Option<String> {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        }
    }

    fn tty(&self) -> bool {
        std::io::IsTerminal::is_terminal(&std::io::stdin())
    }
}
pub fn run(options: &Options) -> i32 {
    run_with(options, &Host, &mut Terminal)
}
pub fn run_with(options: &Options, system: &dyn System, console: &mut dyn Console) -> i32 {
    let mode = system.install_mode();
    // a binary is a build of a tag, so its `--edge` is the newest release that includes
    // prereleases; a source install can take main itself
    let (reference, description) = if mode == BINARY {
        if options.edge {
            system.latest_prerelease()
        } else {
            system.latest_stable()
        }
    } else if options.edge {
        system.latest_edge()
    } else {
        system.latest_stable()
    };
    let channel = if options.edge { EDGE } else { STABLE };
    let here = current_version();
    let commit = system.current_commit();

    let installed = if commit.is_empty() {
        format!("installed : ompwire {here}")
    } else {
        format!("installed : ompwire {here} ({commit})")
    };
    console.say(&installed);
    console.say(&format!("installer : {mode}"));
    console.say(&format!("channel   : {channel} -> {description}"));

    if options.check {
        console.say("no changes made (--check)");
        return 0;
    }

    match mode.as_str() {
        CHECKOUT => {
            let root = system.checkout_root();
            console.say(&format!(
                "\nthis is a source checkout, so update it with git:\n  git -C {} fetch --tags && git -C {} checkout {}\n  then rebuild it: cargo build --release",
                root.display(),
                root.display(),
                reference
            ));
            if !options.force {
                return 0;
            }
            if let Err(exc) = system.git_checkout(&reference) {
                console.fail(&format!("git checkout failed: {exc}"));
                return 1;
            }
            console.say(&format!(
                "checkout at {reference}. Rebuild it with: cargo build --release"
            ));
            if options.restart {
                console.say(&format!("gateway   : {}", system.restart_gateway()));
            }
            0
        }
        CARGO => {
            let command = system.command_for(&mode, &reference);
            if command.is_empty() {
                console
                    .fail("could not tell how ompwire was installed; reinstall it with install.sh");
                return 1;
            }
            console.say(&format!("\nrunning: {}", command.join(" ")));
            match system.run_command(&command) {
                Err(exc) => {
                    console.fail(&format!("update failed: {exc}"));
                    1
                }
                Ok(0) => {
                    console.say(&format!("\nupdated to {reference}."));
                    if options.restart {
                        console.say(&format!("gateway   : {}", system.restart_gateway()));
                    } else {
                        console.say(
                            "gateway   : left running (--no-restart). Restart it with: ompwire restart",
                        );
                    }
                    0
                }
                Ok(code) => {
                    console.fail(&format!("update failed with exit code {code}"));
                    code
                }
            }
        }
        _ => {
            console.say(&format!("\ndownloading: {}", asset_url(&reference)));
            match system.install_binary(&reference) {
                Err(exc) => {
                    console.fail(&format!("update failed: {exc}"));
                    1
                }
                Ok(()) => {
                    console.say(&format!("\nupdated to {reference}."));
                    if options.restart {
                        console.say(&format!("gateway   : {}", system.restart_gateway()));
                    } else {
                        console.say(
                            "gateway   : left running (--no-restart). Restart it with: ompwire restart",
                        );
                    }
                    0
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct Fake {
        out: String,
        err: String,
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

        fn input(&mut self, _prompt: &str) -> Option<String> {
            None
        }

        fn tty(&self) -> bool {
            false
        }
    }

    struct Stub {
        mode: &'static str,
        stable: (String, String),
        edge: (String, String),
        prerelease: (String, String),
        commit: String,
        commands: RefCell<Vec<Vec<String>>>,
        restarted: RefCell<bool>,
        installed: RefCell<Vec<String>>,
        checkout: RefCell<Vec<String>>,
    }

    impl Default for Stub {
        fn default() -> Stub {
            Stub {
                mode: "cargo",
                stable: ("v0.2.0".into(), "ompwire 0.2.0".into()),
                edge: ("main".into(), "main".into()),
                prerelease: ("v0.3.0-rc.1".into(), "ompwire 0.3.0-rc.1".into()),
                commit: String::new(),
                commands: RefCell::new(Vec::new()),
                restarted: RefCell::new(false),
                installed: RefCell::new(Vec::new()),
                checkout: RefCell::new(Vec::new()),
            }
        }
    }

    impl System for Stub {
        fn install_mode(&self) -> String {
            self.mode.to_string()
        }

        fn latest_stable(&self) -> (String, String) {
            self.stable.clone()
        }

        fn latest_edge(&self) -> (String, String) {
            self.edge.clone()
        }

        fn latest_prerelease(&self) -> (String, String) {
            self.prerelease.clone()
        }

        fn current_commit(&self) -> String {
            self.commit.clone()
        }

        fn command_for(&self, mode: &str, reference: &str) -> Vec<String> {
            command_for(mode, reference)
        }

        fn run_command(&self, command: &[String]) -> Result<i32, String> {
            self.commands.borrow_mut().push(command.to_vec());
            Ok(0)
        }

        fn git_checkout(&self, reference: &str) -> Result<(), String> {
            self.checkout.borrow_mut().push(reference.to_string());
            Ok(())
        }

        fn install_binary(&self, tag: &str) -> Result<(), String> {
            self.installed.borrow_mut().push(tag.to_string());
            Ok(())
        }

        fn restart_gateway(&self) -> String {
            *self.restarted.borrow_mut() = true;
            "restarted (pid 999)".to_string()
        }

        fn checkout_root(&self) -> PathBuf {
            PathBuf::from("/repo")
        }
    }

    struct Panics;
    impl System for Panics {
        fn install_mode(&self) -> String {
            "cargo".into()
        }
        fn latest_stable(&self) -> (String, String) {
            ("v0.2.0".into(), "ompwire 0.2.0".into())
        }
        fn latest_edge(&self) -> (String, String) {
            ("main".into(), "main".into())
        }
        fn latest_prerelease(&self) -> (String, String) {
            ("main".into(), "main".into())
        }
        fn current_commit(&self) -> String {
            String::new()
        }
        fn command_for(&self, _mode: &str, _reference: &str) -> Vec<String> {
            Vec::new()
        }
        fn run_command(&self, _command: &[String]) -> Result<i32, String> {
            panic!("an update must not run with --check");
        }
        fn git_checkout(&self, _reference: &str) -> Result<(), String> {
            panic!("an update must not run with --check");
        }
        fn install_binary(&self, _tag: &str) -> Result<(), String> {
            panic!("an update must not run with --check");
        }
        fn restart_gateway(&self) -> String {
            panic!("--check restarted");
        }
        fn checkout_root(&self) -> PathBuf {
            PathBuf::from("/repo")
        }
    }

    #[test]
    fn semver_ordering_beats_string_ordering() {
        let names = vec![
            "v0.9.9".to_string(),
            "v0.10.0".to_string(),
            "v0.2.1".to_string(),
        ];
        assert_eq!(newest(&names).as_deref(), Some("v0.10.0"));
    }

    #[test]
    fn command_for_each_installer() {
        let cargo = command_for(CARGO, "v1.2.3");
        assert_eq!(
            cargo[..5],
            ["cargo", "install", "--force", "--git", GIT_URL]
        );
        assert_eq!(cargo[5..7], ["--tag", "v1.2.3"]);
        assert_eq!(cargo[7], "ompwire");

        let main = command_for(CARGO, "main");
        assert_eq!(main[5..7], ["--branch", "main"]);

        assert!(command_for(CHECKOUT, "v1.2.3").is_empty());
        assert!(command_for(BINARY, "v1.2.3").is_empty());
    }

    #[test]
    fn stable_falls_back_to_tags_then_main() {
        assert_eq!(
            latest_stable_with(
                None,
                vec!["v0.1.0".into(), "v0.2.0".into(), "v0.10.0".into()]
            ),
            ("v0.10.0".to_string(), "tag v0.10.0".to_string())
        );
        let (reference, description) = latest_stable_with(None, Vec::new());
        assert_eq!(reference, "main");
        assert!(description.contains("no release"));
    }

    #[test]
    fn stable_prefers_a_published_release() {
        let release = serde_json::json!({"tag_name": "v9.9.9", "name": "ompwire 9.9.9"});
        assert_eq!(
            latest_stable_with(Some(release), vec!["v0.1.0".into()]),
            ("v9.9.9".to_string(), "ompwire 9.9.9".to_string())
        );
    }

    #[test]
    fn edge_reports_the_main_commit() {
        let commit = serde_json::json!({
            "sha": "abcdef1234567890",
            "commit": {"message": "feat: something\n\nbody"},
        });
        let (reference, description) = latest_edge_with(Some(commit));
        assert_eq!(reference, "main");
        assert!(description.contains("abcdef1") && description.contains("feat: something"));
    }

    #[test]
    fn a_binary_edge_is_the_newest_release_that_includes_prereleases() {
        let releases = serde_json::json!([
            {"tag_name": "v0.3.0-rc.2", "name": "ompwire 0.3.0-rc.2", "prerelease": true},
            {"tag_name": "v0.2.0", "name": "ompwire 0.2.0", "prerelease": false},
        ]);
        assert_eq!(
            latest_prerelease_with(Some(releases), Vec::new()),
            ("v0.3.0-rc.2".to_string(), "ompwire 0.3.0-rc.2".to_string())
        );
    }

    #[test]
    fn install_mode_detects_a_checkout_cargo_and_a_release_asset() {
        let _sb = Sandbox::new();
        let checkout = crate::paths::home().join("src/ompwire/target/release/ompwire");
        std::fs::create_dir_all(crate::paths::home().join("src/ompwire/.git")).expect("git dir");
        std::fs::create_dir_all(checkout.parent().expect("parent")).expect("target");
        assert_eq!(mode_of(&checkout), CHECKOUT);

        // cargo installs into $CARGO_HOME/bin, which cargo itself sets for a test binary
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::home().join(".cargo"));
        assert_eq!(mode_of(&cargo_home.join("bin/ompwire")), CARGO);

        let binary = crate::paths::home().join(".local/bin/ompwire");
        assert_eq!(mode_of(&binary), BINARY);
    }

    #[test]
    fn the_release_asset_is_the_tarball_release_yml_publishes() {
        // release.yml builds dist/ompwire-<version>-<target>.tar.gz; update and install.sh
        // must ask for exactly that name or a binary install 404s on every update
        let name = asset_name("v1.2.3");
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(name, "ompwire-1.2.3-x86_64-unknown-linux-musl.tar.gz");
        }
        assert!(asset_url("v1.2.3").ends_with(&format!("/releases/download/v1.2.3/{name}")));
    }

    #[test]
    fn sha256sums_lines_are_read_in_both_release_and_local_form() {
        let sums = "aa11  ompwire-1.2.3-x86_64-unknown-linux-musl.tar.gz\n\
                    BB22  ./ompwire-1.2.3-aarch64-unknown-linux-musl.tar.gz\n\
                    cc33  SHA256SUMS\n";
        assert_eq!(
            listed_hash(sums, "ompwire-1.2.3-x86_64-unknown-linux-musl.tar.gz").as_deref(),
            Some("aa11")
        );
        assert_eq!(
            listed_hash(sums, "ompwire-1.2.3-aarch64-unknown-linux-musl.tar.gz").as_deref(),
            Some("bb22")
        );
        // a prefix of a listed name is not that name
        assert_eq!(listed_hash(sums, "ompwire-1.2.3"), None);
    }

    #[test]
    fn run_check_changes_nothing() {
        let mut console = Fake::default();
        let code = run_with(
            &Options {
                check: true,
                ..Default::default()
            },
            &Panics,
            &mut console,
        );
        assert_eq!(code, 0);
        assert!(
            console.out.contains("channel   : stable -> ompwire 0.2.0"),
            "{}",
            console.out
        );
        assert!(console.out.contains("no changes made"));
    }

    #[test]
    fn check_never_restarts() {
        let mut console = Fake::default();
        assert_eq!(
            run_with(
                &Options {
                    check: true,
                    ..Default::default()
                },
                &Panics,
                &mut console
            ),
            0
        );
    }

    #[test]
    fn no_restart_leaves_the_gateway_alone() {
        let stub = Stub {
            mode: "cargo",
            ..Default::default()
        };
        let mut console = Fake::default();
        let code = run_with(
            &Options {
                restart: false,
                ..Default::default()
            },
            &stub,
            &mut console,
        );
        assert_eq!(code, 0);
        assert!(console.out.contains("left running") && console.out.contains("ompwire restart"));
        assert!(!*stub.restarted.borrow());
        assert_eq!(stub.commands.borrow().len(), 1);
    }

    #[test]
    fn a_cargo_install_reruns_the_installer_and_restarts() {
        let stub = Stub::default();
        let mut console = Fake::default();
        assert_eq!(run_with(&Options::default(), &stub, &mut console), 0);
        assert_eq!(stub.commands.borrow()[0][..2], ["cargo", "install"]);
        assert!(console.out.contains("updated to v0.2.0."));
        assert!(console.out.contains("gateway   : restarted (pid 999)"));
    }

    #[test]
    fn a_binary_install_downloads_the_tag_and_restarts() {
        let stub = Stub {
            mode: "binary",
            ..Default::default()
        };
        let mut console = Fake::default();
        assert_eq!(run_with(&Options::default(), &stub, &mut console), 0);
        assert_eq!(*stub.installed.borrow(), vec!["v0.2.0".to_string()]);
        assert!(console.out.contains("downloading: https://github.com/"));
        assert!(console.out.contains("gateway   : restarted (pid 999)"));

        let edge = Stub {
            mode: "binary",
            ..Default::default()
        };
        let mut console = Fake::default();
        assert_eq!(
            run_with(
                &Options {
                    edge: true,
                    ..Default::default()
                },
                &edge,
                &mut console
            ),
            0
        );
        assert_eq!(*edge.installed.borrow(), vec!["v0.3.0-rc.1".to_string()]);
    }

    #[test]
    fn a_checkout_prints_the_git_and_cargo_commands() {
        let stub = Stub {
            mode: "checkout",
            ..Default::default()
        };
        let mut console = Fake::default();
        assert_eq!(run_with(&Options::default(), &stub, &mut console), 0);
        assert!(
            console
                .out
                .contains("git -C /repo fetch --tags && git -C /repo checkout v0.2.0")
        );
        assert!(console.out.contains("cargo build --release"));
        assert!(
            stub.checkout.borrow().is_empty(),
            "--force decides whether the checkout moves"
        );

        let mut console = Fake::default();
        assert_eq!(
            run_with(
                &Options {
                    force: true,
                    ..Default::default()
                },
                &stub,
                &mut console
            ),
            0
        );
        assert_eq!(*stub.checkout.borrow(), vec!["v0.2.0".to_string()]);
    }

    #[test]
    fn current_version_is_the_crate_version() {
        assert_eq!(current_version(), crate::VERSION);
        assert_eq!(current_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn transport_command_prefers_the_line_that_runs_the_transport() {
        // A `zsh -lic ... | tee` wrapper must not be respawned: it would stack a second tee.
        let shell_line = vec![
            "/usr/bin/zsh".to_string(),
            "-lic".to_string(),
            "cd /repo && exec .venv/bin/ompwire gateway _run telegram | tee log".to_string(),
        ];
        let python_line = vec![
            "/repo/.venv/bin/python3".to_string(),
            ".venv/bin/ompwire".to_string(),
            "gateway".to_string(),
            "_run".to_string(),
            "telegram".to_string(),
        ];
        assert_eq!(
            transport_command(&python_line, "ompwire gateway _run telegram"),
            python_line
        );
        assert_eq!(
            transport_command(
                &shell_line,
                "/usr/bin/zsh -lic ... ompwire gateway _run telegram"
            ),
            shell_line
        );
    }

    #[test]
    fn an_old_command_line_is_still_recognised() {
        // processes started by 0.17 still spell it `serve` or `gateway run`, and the python
        // launcher spells it `python -m ompwire`
        let serve = vec!["/usr/local/bin/ompwire".to_string(), "serve".to_string()];
        assert_eq!(transport_command(&serve, "ompwire serve"), serve);
        let run = vec![
            "/usr/local/bin/ompwire".to_string(),
            "gateway".to_string(),
            "run".to_string(),
            "telegram".to_string(),
        ];
        assert_eq!(transport_command(&run, "ompwire gateway run telegram"), run);
        let module = vec![
            "/usr/bin/python3".to_string(),
            "-m".to_string(),
            "ompwire".to_string(),
            "gateway".to_string(),
            "_run".to_string(),
            "telegram".to_string(),
        ];
        assert_eq!(
            transport_command(&module, "python3 -m ompwire gateway _run telegram"),
            module
        );
        assert!(transport_command(&["/usr/bin/psql".to_string()], "psql").is_empty());
    }

    #[test]
    fn no_transport_means_nothing_to_restart() {
        let hooks = Hooks {
            active_units: Box::new(Vec::new),
            serves: Box::new(Vec::new),
            ..Hooks::default()
        };
        assert!(restart_with(&hooks, 1.0).contains("nothing to restart"));
    }

    #[test]
    fn systemd_unit_is_used_when_active() {
        let restarted = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&restarted);
        let hooks = Hooks {
            active_units: Box::new(|| vec!["ompwire-telegram".to_string()]),
            restart_unit: Box::new(move |unit| {
                record.borrow_mut().push(unit.to_string());
                Ok(())
            }),
            ..Hooks::default()
        };
        let message = restart_with(&hooks, 1.0);
        assert!(message.contains("systemd"), "{message}");
        assert_eq!(*restarted.borrow(), vec!["ompwire-telegram".to_string()]);
    }

    #[test]
    fn every_active_gateway_unit_is_restarted() {
        let restarted = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&restarted);
        let hooks = Hooks {
            active_units: Box::new(|| {
                vec![
                    "ompwire-telegram".to_string(),
                    "ompwire-telegram-2".to_string(),
                ]
            }),
            restart_unit: Box::new(move |unit| {
                record.borrow_mut().push(unit.to_string());
                Ok(())
            }),
            ..Hooks::default()
        };
        let message = restart_with(&hooks, 1.0);
        assert_eq!(
            *restarted.borrow(),
            vec![
                "ompwire-telegram".to_string(),
                "ompwire-telegram-2".to_string()
            ]
        );
        assert!(message.contains("ompwire-telegram-2"));
    }

    #[test]
    fn a_bare_process_is_stopped_and_respawned() {
        let killed = Rc::new(RefCell::new(Vec::new()));
        let spawned = Rc::new(RefCell::new(Vec::new()));
        let signals = Rc::clone(&killed);
        let respawns = Rc::clone(&spawned);
        let hooks = Hooks {
            active_units: Box::new(Vec::new),
            serves: Box::new(|| {
                vec![(
                    4242,
                    "python3 .venv/bin/ompwire gateway _run telegram".to_string(),
                )]
            }),
            argv: Box::new(|_pid| {
                vec![
                    "/repo/.venv/bin/python3".to_string(),
                    ".venv/bin/ompwire".to_string(),
                    "gateway".to_string(),
                    "_run".to_string(),
                    "telegram".to_string(),
                ]
            }),
            cwd: Box::new(|_pid| Some(PathBuf::from("/repo"))),
            kill: Box::new(move |pid, signal| {
                signals.borrow_mut().push((pid, signal));
                signal != 0 // SIGTERM lands; the probe afterwards finds it gone
            }),
            spawn: Box::new(move |argv, cwd, _log| {
                respawns
                    .borrow_mut()
                    .push((argv.to_vec(), cwd.map(Path::to_path_buf)));
                Ok(999)
            }),
            log_file: Box::new(String::new),
            restart_unit: Box::new(|_unit| Ok(())),
        };

        let message = restart_with(&hooks, 0.2);
        assert!(
            message.contains("restarted") && message.contains("999"),
            "{message}"
        );
        assert_eq!(killed.borrow()[0], (4242, 15));
        assert!(killed.borrow()[1..].iter().all(|(_, signal)| *signal == 0));
        assert_eq!(
            spawned.borrow()[0].0,
            vec![
                "/repo/.venv/bin/python3".to_string(),
                ".venv/bin/ompwire".to_string(),
                "gateway".to_string(),
                "_run".to_string(),
                "telegram".to_string(),
            ]
        );
    }

    #[test]
    fn a_transport_that_cannot_be_planned_is_reported_after_stopping_it() {
        let hooks = Hooks {
            active_units: Box::new(Vec::new),
            serves: Box::new(|| vec![(7, "psql".to_string())]),
            argv: Box::new(|_pid| vec!["/usr/bin/psql".to_string()]),
            cwd: Box::new(|_pid| None),
            kill: Box::new(|_pid, _signal| false),
            spawn: Box::new(|_argv, _cwd, _log| Ok(1)),
            log_file: Box::new(String::new),
            restart_unit: Box::new(|_unit| Ok(())),
        };
        assert!(restart_with(&hooks, 0.2).contains("could not tell how to start it again"));
    }
}
