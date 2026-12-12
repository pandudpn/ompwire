//! Keep the bot token out of log files.
//!
//! Every request URL carries the Telegram token in its path (`/bot<id>:<secret>/getUpdates`), so a
//! plain log setup writes the secret to disk on every poll. This filter rewrites it before anything
//! reaches a handler.

use crate::paths;
use anyhow::{Context, Result};
use regex::Regex;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(bot\d{6,}:)[A-Za-z0-9_-]{20,}").unwrap());

/// The log a rotation may grow to, and how many old ones are kept beside it.
const MAX_LOG_BYTES: u64 = 5_000_000;
const LOG_BACKUPS: usize = 3;

/// Replace the secret half of a bot token, keep the id: `bot123456789:***`.
pub fn redact(text: &str) -> String {
    TOKEN_RE.replace_all(text, "${1}***").into_owned()
}

/// An error on its way into a chat, filtered the way the log is.
///
/// `Display` on a request error carries the URL it was sent to, and a request to Telegram carries
/// the bot token in that URL. Quoting the error to a chat would put the secret there.
pub fn redact_error(error: impl std::fmt::Display) -> String {
    redact(&error.to_string())
}

/// `"debug"` → DEBUG; an unknown level is INFO, the way Python's `getattr(logging, …)` falls back.
pub fn level_filter(level: &str) -> LevelFilter {
    match level.trim().to_ascii_uppercase().as_str() {
        "TRACE" => LevelFilter::TRACE,
        "DEBUG" => LevelFilter::DEBUG,
        "WARN" | "WARNING" => LevelFilter::WARN,
        "ERROR" | "CRITICAL" => LevelFilter::ERROR,
        _ => LevelFilter::INFO,
    }
}

/// Install the process logger: stderr, plus a size-rotating file when a path is given. Every line
/// passes through [`redact`] on its way to either writer.
pub fn install(level: &str, file: Option<&Path>) -> Result<()> {
    let mut writer = None;
    if let Some(path) = file {
        let path = paths::expand(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        writer = Some(SharedWriter::new(path, MAX_LOG_BYTES, LOG_BACKUPS)?);
    }
    let file_layer = writer.map(|writer| {
        tracing_subscriber::fmt::layer()
            .event_format(RedactedLine)
            .with_writer(writer)
    });
    // A second install (a test, a command that reconfigures) must not panic; the first wins.
    let _ = tracing_subscriber::registry()
        .with(level_filter(level))
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(RedactedLine)
                .with_writer(io::stderr),
        )
        .with(file_layer)
        .try_init();
    Ok(())
}

/// Rewrite an existing log in place, replacing any token it already captured. Returns how many.
pub fn scrub_file(path: impl AsRef<Path>) -> Result<usize> {
    let target = paths::expand(path);
    if !target.is_file() {
        return Ok(0);
    }
    let bytes = std::fs::read(&target).with_context(|| format!("reading {}", target.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let replaced = TOKEN_RE.find_iter(&text).count();
    let cleaned = redact(&text);
    if cleaned == text {
        return Ok(0);
    }
    let temp = target.with_file_name(format!(
        "{}.scrub",
        target
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default()
    ));
    std::fs::write(&temp, cleaned.as_bytes())
        .with_context(|| format!("writing {}", temp.display()))?;
    if let Ok(metadata) = target.metadata() {
        let mode = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o777;
        let _ = std::fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(mode));
    }
    std::fs::rename(&temp, &target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(replaced)
}

/// `%(asctime)s %(levelname)s %(name)s: %(message)s`, redacted before it is written.
struct RedactedLine;

impl<S, N> FormatEvent<S, N> for RedactedLine
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let meta = event.metadata();
        let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
        let line = format!(
            "{stamp} {} {}: {}\n",
            meta.level(),
            meta.target(),
            fields.text
        );
        writer.write_str(&redact(&line))
    }
}

#[derive(Default)]
struct Fields {
    text: String,
}

impl Fields {
    fn push(&mut self, name: &str, value: &str) {
        if name == "message" {
            self.text.push_str(value);
            return;
        }
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(name);
        self.text.push('=');
        self.text.push_str(value);
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field.name(), value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.push(field.name(), &format!("{value:?}"));
    }
}

/// A log file that rolls over at `max_bytes`, keeping `backups` old files beside it.
struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    backups: usize,
    handle: File,
    written: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, max_bytes: u64, backups: usize) -> io::Result<RotatingFile> {
        let handle = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = handle.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(RotatingFile {
            path,
            max_bytes,
            backups,
            handle,
            written,
        })
    }

    fn roll(&mut self) -> io::Result<()> {
        self.handle.flush()?;
        if self.backups == 0 {
            return Ok(());
        }
        let numbered = |index: usize| -> PathBuf {
            let mut name = self.path.clone().into_os_string();
            name.push(format!(".{index}"));
            PathBuf::from(name)
        };
        let _ = std::fs::remove_file(numbered(self.backups));
        for index in (1..self.backups).rev() {
            if numbered(index).exists() {
                std::fs::rename(numbered(index), numbered(index + 1))?;
            }
        }
        if self.path.exists() {
            std::fs::rename(&self.path, numbered(1))?;
        }
        self.handle = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.written = 0;
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.max_bytes > 0
            && self.written > 0
            && self.written + bytes.len() as u64 > self.max_bytes
        {
            self.roll()?;
        }
        self.handle.write_all(bytes)?;
        self.handle.flush()?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// What a tracing layer hands its formatted events to: one shared, rotating file.
#[derive(Clone)]
struct SharedWriter(Arc<Mutex<RotatingFile>>);

impl SharedWriter {
    fn new(path: PathBuf, max_bytes: u64, backups: usize) -> io::Result<SharedWriter> {
        Ok(SharedWriter(Arc::new(Mutex::new(RotatingFile::open(
            path, max_bytes, backups,
        )?))))
    }
}

impl Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut file = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.append(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut file = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.handle.flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedWriter {
    type Writer = SharedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    const TOKEN: &str = "123456789:AAtest-only-not-a-real-token_abcdefghij";

    fn line() -> String {
        format!(
            "HTTP Request: POST https://api.telegram.org/bot{TOKEN}/getUpdates \"HTTP/1.1 200 OK\""
        )
    }

    #[test]
    fn redact_replaces_the_secret_and_keeps_the_bot_id() {
        let cleaned = redact(&line());
        assert!(!cleaned.contains(TOKEN));
        assert!(cleaned.contains("bot123456789:***"));
    }

    #[test]
    fn an_error_bound_for_a_chat_loses_the_token() {
        let error = format!(
            "error sending request for url \
             (https://api.telegram.org/file/bot{TOKEN}/documents/file_1.pdf)"
        );
        let shown = redact_error(&error);
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(shown.contains("bot123456789:***"), "{shown}");
    }

    #[test]
    fn redact_leaves_anything_else_alone() {
        assert_eq!(redact("bot12345:short"), "bot12345:short");
        assert_eq!(redact("nothing to see"), "nothing to see");
    }

    fn scratch() -> PathBuf {
        let dir = paths::state_dir();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scrub_rewrites_an_existing_file() {
        let _sb = Sandbox::new();
        let path = scratch().join("ompwire.log");
        std::fs::write(&path, format!("ok\n{}\n{}\n", line(), line())).unwrap();

        assert_eq!(scrub_file(&path).unwrap(), 2);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(TOKEN));
        assert_eq!(text.matches("bot123456789:***").count(), 2);
        assert_eq!(scrub_file(&path).unwrap(), 0); // idempotent
        assert_eq!(
            scrub_file(paths::state_dir().join("missing.log")).unwrap(),
            0
        );
    }

    #[test]
    fn a_file_rolls_over_and_keeps_three_old_ones() {
        let _sb = Sandbox::new();
        let path = scratch().join("ompwire.log");
        let mut writer = SharedWriter::new(path.clone(), 100, LOG_BACKUPS).unwrap();
        for _ in 0..10 {
            writer.write_all(&[b'x'; 40]).unwrap();
        }
        assert!(path.exists());
        assert!(path.with_file_name("ompwire.log.1").exists());
        assert!(path.with_file_name("ompwire.log.2").exists());
        assert!(path.with_file_name("ompwire.log.3").exists());
        assert!(!path.with_file_name("ompwire.log.4").exists());
    }

    #[test]
    fn an_unknown_level_is_info() {
        assert_eq!(level_filter("debug"), LevelFilter::DEBUG);
        assert_eq!(level_filter("WARNING"), LevelFilter::WARN);
        assert_eq!(level_filter("nonsense"), LevelFilter::INFO);
    }

    #[test]
    fn a_formatted_line_is_redacted() {
        let mut fields = Fields::default();
        fields.push("message", &line());
        let rendered = format!("{} INFO http: {}\n", "2026-12-11 10:00:00,000", fields.text);
        assert!(!redact(&rendered).contains(TOKEN));
    }

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn install_writes_a_redacted_line_to_its_file() {
        let _sb = Sandbox::new();
        let path = scratch().join("gateway.log");
        install("info", Some(&path)).unwrap();
        tracing::info!("poll https://api.telegram.org/bot{TOKEN}/getUpdates");

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("bot123456789:***"), "{text}");
        assert!(text.contains("INFO"), "{text}");
    }

    #[test]
    fn a_logged_event_is_redacted_before_it_reaches_the_handler() {
        // the Rust replacement for Python's logging.Filter: the token leaves the line before it
        // is written anywhere
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::registry().with(LevelFilter::INFO).with(
            tracing_subscriber::fmt::layer()
                .event_format(RedactedLine)
                .with_writer(buffer.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("POST https://api.telegram.org/bot{TOKEN}/getMe {}", 200);
        });

        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("bot123456789:***"), "{text}");
        assert!(text.contains("INFO"), "{text}");
        assert!(text.ends_with('\n'), "{text}");
    }

    #[test]
    fn filter_cleans_both_message_and_arguments() {
        // Python's logging.Filter cleaned record.msg and record.args; here a token can also arrive
        // in a field, so every part of the line is redacted once, before it is written
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::registry().with(LevelFilter::INFO).with(
            tracing_subscriber::fmt::layer()
                .event_format(RedactedLine)
                .with_writer(buffer.clone()),
        );
        let url = format!("https://api.telegram.org/bot{TOKEN}/getMe");
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(url = %url, "POST");
        });

        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("bot123456789:***"), "{text}");
    }
}
