//! Every path ompwire reads or writes, in one place.
//!
//! The Python version patched a dozen module constants in `conftest.py` so tests could not
//! reach the live install; twice a constant nobody patched deleted real state. Here no module
//! builds a path from `$HOME` itself: everything goes through this file, and a test installs one
//! [`Sandbox`] that moves all of it, the systemd unit directory included.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, RwLock};

#[derive(Clone, Debug)]
struct Roots {
    home: PathBuf,
    /// `None`: the real `~/.config/ompwire`, or `OMPWIRE_CONFIG_DIR` when set.
    config: Option<PathBuf>,
    units: Option<PathBuf>,
    /// systemd is the host's; a sandbox never calls it.
    systemd: bool,
    /// the agent binary a sandbox pretends is installed (`None` = resolve for real)
    agent: Option<Option<PathBuf>>,
}

static OVERRIDE: RwLock<Option<Roots>> = RwLock::new(None);
static SANDBOX_LOCK: Mutex<()> = Mutex::new(());

fn roots() -> Option<Roots> {
    OVERRIDE.read().ok().and_then(|guard| guard.clone())
}

/// `$HOME`, or the sandbox's home.
pub fn home() -> PathBuf {
    if let Some(roots) = roots() {
        return roots.home;
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `~` and `~/` expanded against [`home`]; anything else unchanged.
pub fn expand(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    let text = path.to_string_lossy();
    if text == "~" {
        return home();
    }
    if let Some(rest) = text.strip_prefix("~/") {
        return home().join(rest);
    }
    path.to_path_buf()
}

/// `OMPWIRE_CONFIG_DIR` when set: a second install or a sandbox, read instead of the real one.
pub fn config_dir_override() -> Option<PathBuf> {
    if let Some(roots) = roots() {
        return Some(
            roots
                .config
                .unwrap_or_else(|| roots.home.join(".config/ompwire")),
        );
    }
    let value = std::env::var("OMPWIRE_CONFIG_DIR").unwrap_or_default();
    let value = value.trim();
    (!value.is_empty()).then(|| expand(value))
}

/// The install's root: config.toml, gateways/, schedules.toml, cli/, files/, overrides.json.
pub fn config_dir() -> PathBuf {
    config_dir_override().unwrap_or_else(|| home().join(".config/ompwire"))
}

/// Same as [`config_dir`]: since 0.17.3 runtime state lives beside the config.
pub fn state_dir() -> PathBuf {
    config_dir()
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn env_file() -> PathBuf {
    config_dir().join(".env")
}

pub fn overrides_file() -> PathBuf {
    state_dir().join("overrides.json")
}

pub fn gateways_dir() -> PathBuf {
    config_dir().join("gateways")
}

/// One gateway's folder: gateway.toml, .env, SOUL.md, sessions.db, log, lock.
pub fn gateway_dir(name: &str) -> PathBuf {
    gateways_dir().join(name)
}

/// The v0.14 single definitions file, read only to migrate from it.
pub fn legacy_gateways_file() -> PathBuf {
    config_dir().join("gateways.toml")
}

/// Up to 0.17 state lived here; `config::migrate_state_dir` moves it.
pub fn legacy_state_dir() -> PathBuf {
    home().join(".local/state/ompwire")
}

/// Where a pip/uv install once kept data; uninstall removes it.
pub fn data_dir() -> PathBuf {
    home().join(".local/share/ompwire")
}

pub fn schedules_file() -> PathBuf {
    config_dir().join("schedules.toml")
}

pub fn schedule_logs_dir() -> PathBuf {
    state_dir().join("schedule-logs")
}

/// `ompwire chat`'s own state.
pub fn cli_dir() -> PathBuf {
    state_dir().join("cli")
}

/// systemd --user unit directory. A sandbox moves it: in Python a `gateway start --force`
/// under `OMPWIRE_CONFIG_DIR` rewrote the live unit, because only the config moved.
pub fn unit_dir() -> PathBuf {
    if let Some(roots) = roots() {
        return roots
            .units
            .unwrap_or_else(|| roots.home.join(".config/systemd/user"));
    }
    if let Ok(value) = std::env::var("OMPWIRE_UNIT_DIR") {
        if !value.trim().is_empty() {
            return expand(value.trim());
        }
    }
    home().join(".config/systemd/user")
}

/// False inside a sandbox: nothing in a test calls the host's systemd.
pub fn systemd_allowed() -> bool {
    roots().map(|r| r.systemd).unwrap_or(true)
}

/// A sandbox's stand-in for agent resolution; `None` means resolve for real.
pub fn agent_override() -> Option<Option<PathBuf>> {
    roots().and_then(|r| r.agent)
}

pub fn omp_dir() -> PathBuf {
    home().join(".omp/agent")
}

pub fn omp_config_file() -> PathBuf {
    omp_dir().join("config.yml")
}

pub fn omp_sessions_dir() -> PathBuf {
    omp_dir().join("sessions")
}

pub fn omp_mcp_file() -> PathBuf {
    omp_dir().join("mcp.json")
}

/// A test's private machine. Holding it serialises every test that touches paths (env and the
/// override are process-wide); dropping it restores the real paths.
pub struct Sandbox {
    pub root: tempfile_dir::TempDir,
    _lock: MutexGuard<'static, ()>,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let lock = SANDBOX_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let root = tempfile_dir::TempDir::new();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).expect("sandbox home");
        *OVERRIDE.write().unwrap_or_else(|p| p.into_inner()) = Some(Roots {
            home,
            config: Some(root.path().join("config")),
            units: Some(root.path().join("units")),
            systemd: false,
            agent: Some(Some(PathBuf::from("/usr/bin/omp"))),
        });
        Sandbox { root, _lock: lock }
    }

    pub fn path(&self) -> &Path {
        self.root.path()
    }

    /// Pretend the agent is (or is not) installed.
    pub fn set_agent(&self, agent: Option<PathBuf>) {
        if let Some(roots) = OVERRIDE.write().unwrap_or_else(|p| p.into_inner()).as_mut() {
            roots.agent = Some(agent);
        }
    }
}

impl Default for Sandbox {
    fn default() -> Self {
        Sandbox::new()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        *OVERRIDE.write().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// A temp directory without a dev-dependency: the sandbox is usable from integration tests and
/// from `ompwire` itself (`doctor --selftest` style probes).
pub mod tempfile_dir {
    use std::path::{Path, PathBuf};

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> TempDir {
            let base = std::env::temp_dir();
            let path = base.join(format!(
                "ompwire-sandbox-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            TempDir(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Default for TempDir {
        fn default() -> Self {
            TempDir::new()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_moves_every_writable_path() {
        let sandbox = Sandbox::new();
        let root = sandbox.path().to_path_buf();
        for path in [
            config_dir(),
            unit_dir(),
            home(),
            legacy_state_dir(),
            data_dir(),
            omp_dir(),
            overrides_file(),
        ] {
            assert!(
                path.starts_with(&root),
                "{} escaped the sandbox",
                path.display()
            );
        }
        assert!(!systemd_allowed());
    }
}
