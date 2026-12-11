//! SQLite store mapping a chat/transport key to an ACP session id.
//!
//! The whole point of `session/load` is that history lives inside OMP, so the harness only has to
//! remember *which* session belongs to a conversation.

use crate::paths;
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq)]
pub struct SessionRecord {
    pub key: String,
    pub session_id: String,
    pub cwd: String,
    pub model: String,
    pub mode: String,
    pub updated_at: f64,
}

/// One `sessions.db`. The connection sits behind a `Mutex` so a gateway can share the store across
/// tasks with `Arc<SessionStore>`; every method takes `&self` for the same reason.
pub struct SessionStore {
    path: PathBuf,
    conn: Mutex<Connection>,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS sessions (
        key        TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        cwd        TEXT NOT NULL,
        model      TEXT NOT NULL DEFAULT '',
        mode       TEXT NOT NULL DEFAULT '',
        created_at REAL NOT NULL,
        updated_at REAL NOT NULL
    )",
    // Per-chat preferences survive a new session: /model, /mode, /thinking and yolo belong to the
    // conversation, not to one ACP session.
    "CREATE TABLE IF NOT EXISTS prefs (
        key   TEXT NOT NULL,
        name  TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (key, name)
    )",
    // A turn that was running when the gateway went down. A clean end deletes the row; a restart
    // leaves it, and the next start resumes the turn instead of leaving the chat waiting on an
    // answer that is never coming.
    "CREATE TABLE IF NOT EXISTS inflight (
        key        TEXT PRIMARY KEY,
        prompt     TEXT NOT NULL,
        resumes    INTEGER NOT NULL DEFAULT 0,
        started_at REAL NOT NULL
    )",
];

impl SessionStore {
    /// Open (or create) the store at `path`; `~` is expanded and the folder created.
    pub fn open(path: impl AsRef<Path>) -> Result<SessionStore> {
        let path = paths::expand(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        // Python's sqlite3 waits five seconds on a busy writer before raising.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        for statement in SCHEMA {
            conn.execute(statement, [])?;
        }
        Ok(SessionStore {
            path,
            conn: Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&conn).with_context(|| format!("session store {}", self.path.display()))
    }

    /// Remember that a turn started, so a gateway restart resumes it instead of dropping it.
    pub fn begin_turn(&self, key: &str, prompt: &str, resumes: i64) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO inflight (key, prompt, resumes, started_at) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(key) DO UPDATE SET prompt = excluded.prompt, \
                 resumes = excluded.resumes, started_at = excluded.started_at",
                params![key, prompt, resumes, now()],
            )
        })?;
        Ok(())
    }

    pub fn end_turn(&self, key: &str) -> Result<()> {
        self.with(|conn| conn.execute("DELETE FROM inflight WHERE key = ?1", params![key]))?;
        Ok(())
    }

    /// `(key, prompt, resumes)` for unfinished turns whose key starts with `prefix`.
    ///
    /// Each transport resumes only its own keys: a gateway must never pick up a turn that belongs
    /// to another one, and the prefix is the only thing that says which is which.
    pub fn interrupted(&self, prefix: &str) -> Result<Vec<(String, String, i64)>> {
        let escaped = prefix
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("{escaped}%");
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT key, prompt, resumes FROM inflight WHERE key LIKE ?1 ESCAPE '\\'",
            )?;
            let rows = statement.query_map(params![pattern], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
    }

    pub fn prefs(&self, key: &str) -> Result<BTreeMap<String, String>> {
        self.with(|conn| {
            let mut statement = conn.prepare("SELECT name, value FROM prefs WHERE key = ?1")?;
            let rows = statement.query_map(params![key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<BTreeMap<_, _>>>()
        })
    }

    /// Every chat's preferences, for diagnostics that must not guess from the config file.
    pub fn all_prefs(&self) -> Result<BTreeMap<String, BTreeMap<String, String>>> {
        self.with(|conn| {
            let mut statement = conn.prepare("SELECT key, name, value FROM prefs")?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
            for row in rows {
                let (key, name, value) = row?;
                out.entry(key).or_default().insert(name, value);
            }
            Ok(out)
        })
    }

    pub fn set_pref(&self, key: &str, name: &str, value: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "INSERT INTO prefs (key, name, value) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key, name) DO UPDATE SET value = excluded.value",
                params![key, name, value],
            )
        })?;
        Ok(())
    }

    pub fn delete_pref(&self, key: &str, name: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "DELETE FROM prefs WHERE key = ?1 AND name = ?2",
                params![key, name],
            )
        })?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<SessionRecord>> {
        self.with(|conn| {
            let mut statement = conn.prepare("SELECT * FROM sessions WHERE key = ?1")?;
            let mut rows = statement.query(params![key])?;
            match rows.next()? {
                Some(row) => Ok(Some(record_of(row)?)),
                None => Ok(None),
            }
        })
    }

    /// The common write: a session id and its working directory.
    pub fn put(&self, key: &str, session_id: &str, cwd: &str) -> Result<()> {
        self.put_with(key, session_id, cwd, "", "")
    }

    pub fn put_with(
        &self,
        key: &str,
        session_id: &str,
        cwd: &str,
        model: &str,
        mode: &str,
    ) -> Result<()> {
        let now = now();
        self.with(|conn| {
            conn.execute(
                "INSERT INTO sessions (key, session_id, cwd, model, mode, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(key) DO UPDATE SET \
                     session_id = excluded.session_id, \
                     cwd        = excluded.cwd, \
                     model      = excluded.model, \
                     mode       = excluded.mode, \
                     updated_at = excluded.updated_at",
                params![key, session_id, cwd, model, mode, now, now],
            )
        })?;
        Ok(())
    }

    pub fn touch(&self, key: &str) -> Result<()> {
        self.with(|conn| {
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE key = ?2",
                params![now(), key],
            )
        })?;
        Ok(())
    }

    pub fn clear(&self, key: &str) -> Result<()> {
        self.with(|conn| conn.execute("DELETE FROM sessions WHERE key = ?1", params![key]))?;
        Ok(())
    }

    pub fn all(&self) -> Result<Vec<SessionRecord>> {
        self.with(|conn| {
            let mut statement = conn.prepare("SELECT * FROM sessions ORDER BY updated_at DESC")?;
            let rows = statement.query_map([], record_of)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
    }

    /// Close the database. Dropping the store does the same; this is for callers that report errors.
    pub fn close(self) -> Result<()> {
        let conn = self
            .conn
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.close()
            .map_err(|(_, error)| error)
            .context("closing the session store")
    }
}

fn record_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        key: row.get("key")?,
        session_id: row.get("session_id")?,
        cwd: row.get("cwd")?,
        model: row.get("model")?,
        mode: row.get("mode")?,
        updated_at: row.get("updated_at")?,
    })
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    #[test]
    fn prefs_are_per_key_and_survive() {
        let _sb = Sandbox::new();
        let store = SessionStore::open(paths::state_dir().join("s.db")).unwrap();
        store.set_pref("tg:1", "model", "zai/glm-5.1").unwrap();
        store.set_pref("tg:1", "yolo", "on").unwrap();
        store.set_pref("tg:2", "model", "omniroute/chat").unwrap();

        assert_eq!(
            store.prefs("tg:1").unwrap(),
            BTreeMap::from([
                ("model".to_string(), "zai/glm-5.1".to_string()),
                ("yolo".to_string(), "on".to_string()),
            ])
        );
        assert_eq!(
            store.prefs("tg:2").unwrap(),
            BTreeMap::from([("model".to_string(), "omniroute/chat".to_string())])
        );

        store.set_pref("tg:1", "model", "zai/glm-5.3").unwrap(); // upsert, not duplicate
        assert_eq!(store.prefs("tg:1").unwrap()["model"], "zai/glm-5.3");
    }

    #[test]
    fn prefs_can_be_deleted_and_listed_for_diagnostics() {
        let _sb = Sandbox::new();
        let store = SessionStore::open(paths::state_dir().join("s.db")).unwrap();
        store.set_pref("tg:1", "model", "a").unwrap();
        store.set_pref("tg:2", "mode", "plan").unwrap();
        store.delete_pref("tg:1", "model").unwrap();

        assert!(store.prefs("tg:1").unwrap().is_empty());
        let all = store.all_prefs().unwrap();
        assert_eq!(all["tg:2"]["mode"], "plan");
        assert_eq!(all.len(), 1);
    }

    #[test]
    fn interrupted_returns_only_its_own_transport() {
        let _sb = Sandbox::new();
        let store = SessionStore::open(paths::state_dir().join("s.db")).unwrap();
        store.begin_turn("tg:7", "deploy the thing", 0).unwrap();
        store.begin_turn("cli:/tmp/x", "fix the test", 0).unwrap();
        store.begin_turn("tg:8", "and this", 0).unwrap();

        assert_eq!(
            store.interrupted("tg:").unwrap(),
            vec![
                ("tg:7".to_string(), "deploy the thing".to_string(), 0),
                ("tg:8".to_string(), "and this".to_string(), 0),
            ]
        );
        assert_eq!(
            store.interrupted("cli:").unwrap(),
            vec![("cli:/tmp/x".to_string(), "fix the test".to_string(), 0)]
        );
        assert!(store.interrupted("web:").unwrap().is_empty());
    }

    #[test]
    fn a_prefix_with_like_wildcards_is_matched_literally() {
        let _sb = Sandbox::new();
        let store = SessionStore::open(paths::state_dir().join("s.db")).unwrap();
        store.begin_turn("a_b:1", "underscore", 0).unwrap();
        store.begin_turn("axb:1", "other", 0).unwrap();

        assert_eq!(
            store.interrupted("a_b:").unwrap(),
            vec![("a_b:1".to_string(), "underscore".to_string(), 0)]
        );
    }

    #[test]
    fn a_finished_turn_is_forgotten_and_the_resume_count_is_kept() {
        let _sb = Sandbox::new();
        let store = SessionStore::open(paths::state_dir().join("s.db")).unwrap();
        store.begin_turn("tg:1", "first", 2).unwrap();
        assert_eq!(
            store.interrupted("tg:").unwrap(),
            vec![("tg:1".to_string(), "first".to_string(), 2)]
        );
        store.end_turn("tg:1").unwrap();
        assert!(store.interrupted("tg:").unwrap().is_empty());
    }

    #[test]
    fn a_session_round_trips_and_lists_newest_first() {
        let _sb = Sandbox::new();
        let path = paths::state_dir().join("s.db");
        let store = SessionStore::open(&path).unwrap();
        store
            .put_with("tg:1", "session-a", "/work", "zai/glm", "plan")
            .unwrap();
        store.put("tg:2", "session-b", "/work").unwrap();
        store.touch("tg:1").unwrap();

        let record = store.get("tg:1").unwrap().unwrap();
        assert_eq!(record.session_id, "session-a");
        assert_eq!(record.cwd, "/work");
        assert_eq!(record.model, "zai/glm");
        assert_eq!(record.mode, "plan");
        assert!(record.updated_at > 0.0);
        assert!(store.get("tg:9").unwrap().is_none());

        let keys: Vec<String> = store.all().unwrap().into_iter().map(|r| r.key).collect();
        assert_eq!(keys, ["tg:1", "tg:2"]);

        store.clear("tg:1").unwrap();
        assert!(store.get("tg:1").unwrap().is_none());
        drop(store);

        // the file keeps working when another process opens it: same schema, same rows
        let again = SessionStore::open(&path).unwrap();
        assert_eq!(again.get("tg:2").unwrap().unwrap().session_id, "session-b");
        again.close().unwrap();
    }
}
