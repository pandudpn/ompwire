//! One transport per bot.
//!
//! Telegram answers a second poller with 409 Conflict and drops updates, so a second gateway
//! process for the same bot is not a harmless mistake: the bot goes quiet while both processes look
//! healthy. The lock is an flock, which means the kernel releases it the moment the holder dies — a
//! stale file is never a reason to refuse to start.

use crate::paths;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::kill;
use nix::unistd::Pid;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The lock for one gateway; `""` is the shared `ompwire serve` one.
///
/// Per gateway: two gateways may run side by side, the same one may not run twice.
pub fn lock_path(gateway: &str) -> PathBuf {
    if gateway.is_empty() {
        return paths::state_dir().join("serve.lock");
    }
    paths::gateway_dir(gateway).join("serve.lock")
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// Another serve holds the lock.
    #[error("another gateway is running (pid {pid}, lock {})", path.display())]
    AlreadyRunning { pid: i64, path: PathBuf },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The pid holding the lock right now, or `None` when nobody does.
pub fn holder(path: Option<&Path>) -> Option<i64> {
    let target = path.map(Path::to_path_buf).unwrap_or_else(|| lock_path(""));
    if !target.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(&target).ok()?;
    let first_line = raw.trim().lines().next().unwrap_or("");
    let pid: i64 = first_line.split_whitespace().next()?.parse().ok()?;
    alive(pid).then_some(pid)
}

fn alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    match kill(Pid::from_raw(pid), None) {
        Ok(()) | Err(Errno::EPERM) => true,
        Err(_) => false,
    }
}

/// The held lock; dropping it closes the descriptor and the kernel releases the flock.
pub type LockHandle = Flock<std::fs::File>;

/// Take the lock, or return [`LockError::AlreadyRunning`] with the pid that holds it.
pub fn acquire(path: Option<&Path>) -> Result<LockHandle, LockError> {
    let target = path.map(Path::to_path_buf).unwrap_or_else(|| lock_path(""));
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
    let file = options.open(&target)?;
    let mut lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => lock,
        // the lock is held by another open file description: a second `ompwire serve`
        Err((_, error)) => {
            if error == Errno::EWOULDBLOCK || error == Errno::EAGAIN {
                let pid = holder(Some(&target)).unwrap_or(-1);
                return Err(LockError::AlreadyRunning { pid, path: target });
            }
            return Err(LockError::Io(std::io::Error::from_raw_os_error(
                error as i32,
            )));
        }
    };
    lock.set_len(0)?;
    lock.write_all(format!("{}\n", std::process::id()).as_bytes())?;
    lock.sync_all()?;
    Ok(lock)
}

/// Release the lock and remove a lock file that holds nothing.
pub fn release(handle: Option<LockHandle>, path: Option<&Path>) {
    let target = path.map(Path::to_path_buf).unwrap_or_else(|| lock_path(""));
    let Some(lock) = handle else {
        return;
    };
    let _ = lock.set_len(0);
    // an unlock that fails still releases on drop, which closes the descriptor
    let _ = lock.unlock();
    if std::fs::metadata(&target)
        .map(|meta| meta.len() == 0)
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn scratch() -> PathBuf {
        let dir = paths::state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_second_acquire_is_refused_while_the_first_holds_it() {
        let _sb = Sandbox::new();
        let target = scratch().join("serve.lock");
        let handle = acquire(Some(&target)).unwrap();
        // flock is per open file description, so a second descriptor is what a second
        // `ompwire serve` looks like
        let busy = acquire(Some(&target)).unwrap_err();
        match busy {
            LockError::AlreadyRunning { pid, .. } => {
                assert_eq!(pid, std::process::id() as i64);
                assert!(busy.to_string().contains("another gateway is running"));
            }
            other => panic!("expected AlreadyRunning, got {other:?}"),
        }
        release(Some(handle), Some(&target));
        assert!(!target.exists());
    }

    #[test]
    fn a_dead_holder_does_not_block_a_start() {
        let _sb = Sandbox::new();
        let target = scratch().join("serve.lock");
        std::fs::write(&target, "999999\n").unwrap(); // no such pid
        assert_eq!(holder(Some(&target)), None);
        let handle = acquire(Some(&target)).unwrap();
        release(Some(handle), Some(&target));
    }

    #[test]
    fn holder_reads_the_pid_it_wrote() {
        let _sb = Sandbox::new();
        let target = scratch().join("serve.lock");
        let handle = acquire(Some(&target)).unwrap();
        assert_eq!(holder(Some(&target)), Some(std::process::id() as i64));
        release(Some(handle), Some(&target));
    }

    #[test]
    fn a_gateway_lock_lives_beside_its_own_state() {
        let _sb = Sandbox::new();
        assert_eq!(
            lock_path("telegram"),
            paths::gateway_dir("telegram").join("serve.lock")
        );
        assert_eq!(lock_path(""), paths::state_dir().join("serve.lock"));
    }

    #[test]
    fn an_empty_or_garbage_file_has_no_holder() {
        let _sb = Sandbox::new();
        let target = scratch().join("serve.lock");
        assert_eq!(holder(Some(&target)), None); // no file at all
        std::fs::write(&target, "").unwrap();
        assert_eq!(holder(Some(&target)), None);
        std::fs::write(&target, "not-a-pid\n").unwrap();
        assert_eq!(holder(Some(&target)), None);
    }
}
