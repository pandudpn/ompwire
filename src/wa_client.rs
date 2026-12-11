// whatsapp transport agent extends this file: the session lifecycle, QR/pairing linking and the
// message pump live here once the transport is ported. gateways.rs and `gateway list` only need
// the two read-side helpers below, so they are written against the real store already.

use std::path::{Path, PathBuf};

use crate::paths;

/// whatsapp-rust keeps its own sqlite store; the name says which one so nobody mistakes the old
/// whatsmeow file for a link that still works.
pub const SESSION_FILE: &str = "whatsapp-rs.db";
/// whatsmeow's store, from a Python install. A different schema: `gateway list`/`doctor` report
/// such a gateway as "needs relink" instead of pretending it is linked.
pub const LEGACY_SESSION_FILE: &str = "whatsapp.db";

/// The Rust store for one gateway.
pub fn session_path(gateway: &str) -> PathBuf {
    paths::gateway_dir(gateway).join(SESSION_FILE)
}

/// The old whatsmeow store for one gateway, when an install was migrated from Python.
pub fn legacy_session_path(gateway: &str) -> PathBuf {
    paths::gateway_dir(gateway).join(LEGACY_SESSION_FILE)
}

/// The phone number this session is linked as, `None` when it holds no device.
///
/// Read straight from the store so `gateway list` and `doctor` need no connection.
pub fn linked_number(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let connection = rusqlite::Connection::open_with_flags(path, flags).ok()?;
    // `pn` is the phone-number JID the device logged in with: 6281234@s.whatsapp.net
    let pn: String = connection
        .query_row("SELECT pn FROM device LIMIT 1", [], |row| row.get(0))
        .ok()?;
    let user = pn.split('@').next().unwrap_or_default();
    let digits: String = user.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    #[test]
    fn a_session_that_was_never_linked_has_no_number() {
        let _sb = Sandbox::new();
        assert_eq!(linked_number(&session_path("wa")), None);
    }

    #[test]
    fn the_linked_number_comes_from_the_device_row() {
        let _sb = Sandbox::new();
        let path = session_path("wa");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let store = rusqlite::Connection::open(&path).unwrap();
        store
            .execute_batch(
                "CREATE TABLE device (id INTEGER PRIMARY KEY, lid TEXT, pn TEXT, push_name TEXT);
                 INSERT INTO device (id, lid, pn, push_name) VALUES (1, '', '6281234567890@s.whatsapp.net', 'bot');",
            )
            .unwrap();
        drop(store);
        assert_eq!(linked_number(&path).as_deref(), Some("6281234567890"));
    }

    #[test]
    fn the_two_store_names_are_different_files() {
        let _sb = Sandbox::new();
        assert_ne!(session_path("wa"), legacy_session_path("wa"));
        assert!(session_path("wa").ends_with("wa/whatsapp-rs.db"));
        assert!(legacy_session_path("wa").ends_with("wa/whatsapp.db"));
    }
}
