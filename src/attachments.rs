//! Files in both directions.
//!
//! Out: the agent cannot attach anything through ACP, so it names a path and the transport uploads
//! it. The marker rides on the same idea as `<<options: ...>>`:
//!
//! ```text
//! Here is the chart you asked for.
//! <<file: /home/you/report/chart.png>>
//! ```
//!
//! The marker never reaches the chat. Anything the agent marks that is missing, outside the working
//! directory, or too large is reported once as a short line, so a wrong path is visible instead of
//! silent.
//!
//! In: a document the chat sends is saved under the state directory and the agent is told the path.
//! ACP has no generic attachment block, and the agent has a shell, so a path it can read beats a
//! half-supported content type.

use crate::paths;
use fancy_regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

// Own line only, like every marker: a path mentioned inside a sentence is not a request to send it.
// Markdown that decorates the line around the marker is tolerated, because a model that formats its
// reply should not lose the file: `**<<file: ...>>**` matched nothing, sent nothing, and left the raw
// marker in the chat with no warning (chat 749994884, 2026-11-12 23:08, a QR that never arrived).
// Measured wrappers: bold, italic, underscore, backtick, bold-italic, strikethrough, heading,
// blockquote, bullet list, and ordered list all send now.
//
// A leading `>`, `-` or `1.` is only decoration when the line is nothing but the marker: the line
// still has to end after it, or `- <<file: p>> is a bad path` would send a file from prose.
const DECOR: &str = r"(?:\*\*\*|\*\*|__|\*|_|`|~~|#{1,6}|\d+[.)]|[-*+])?";

static MARKER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?im)^[ \t]*(?:>[ \t]*){{0,3}}{DECOR}[ \t]*(<<\s*files?\s*:[^>\n]*?>>)[ \t]*(?:\*\*\*|\*\*|__|\*|_|`|~~)?[ \t]*$"
    ))
    .expect("file marker regex")
});
static MARKER_BODY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<<\s*files?\s*:\s*([^>\n]+?)\s*>>").expect("file body regex")
});
static PARTIAL_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?ism)^[ \t]*(?:>[ \t]*){{0,3}}{DECOR}[ \t]*<<\s*files?\s*:(?:(?!>>).)*\z"
    ))
    .expect("partial file marker regex")
});
static SAFE_NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[^A-Za-z0-9._-]+").expect("safe name regex"));

/// per turn, so one reply cannot turn into a dump
pub const MAX_FILES: usize = 5;
pub const PHOTO_SUFFIXES: [&str; 5] = [".png", ".jpg", ".jpeg", ".webp", ".gif"];
/// above this a photo has to travel as a document
pub const TELEGRAM_PHOTO_MB: u64 = 10;
pub const DEFAULT_MAX_MB: f64 = 20.0;

/// Directories that hold a credential, refused wherever the working directory is.
const SECRET_DIRS: [&str; 5] = [".ssh", ".gnupg", ".aws", ".kube", ".docker"];
/// And the single files that carry the same kind of secret.
const SECRET_FILES: [&str; 3] = [".git-credentials", ".netrc", ".pgpass"];

/// One file the agent asked to send, already checked.
#[derive(Clone, Debug, PartialEq)]
pub struct Outgoing {
    pub path: PathBuf,
    pub size: u64,
}

impl Outgoing {
    pub fn as_photo(&self) -> bool {
        self.as_photo_under(TELEGRAM_PHOTO_MB)
    }

    /// The same rule with a different ceiling, for a transport that allows smaller photos.
    pub fn as_photo_under(&self, photo_mb: u64) -> bool {
        let suffix = format!(
            ".{}",
            self.path
                .extension()
                .map(|ext| ext.to_string_lossy())
                .unwrap_or_default()
        )
        .to_lowercase();
        PHOTO_SUFFIXES.contains(&suffix.as_str())
            && self.size <= photo_mb.saturating_mul(1024 * 1024)
    }
}

/// Return (text without markers, files to send, reasons the rest were dropped).
///
/// `root` is the agent's working directory: a marker pointing outside it is refused, and so is a
/// credential location under the home directory even when it is inside `root`. The live config runs
/// with `cwd = "~"`, where containment alone would admit `~/.ssh/id_rsa`.
pub fn extract(
    text: &str,
    root: impl AsRef<Path>,
    max_mb: f64,
) -> (String, Vec<Outgoing>, Vec<String>) {
    let base = resolve(&paths::expand(root));
    let limit = max_mb.max(0.0) * 1024.0 * 1024.0;
    let mut files: Vec<Outgoing> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();

    for caps in MARKER_LINE.captures_iter(text).flatten() {
        let marker = caps
            .get(1)
            .map(|marker| marker.as_str())
            .unwrap_or_default();
        let body = MARKER_BODY
            .captures(marker)
            .ok()
            .flatten()
            .and_then(|caps| caps.get(1).map(|body| body.as_str().to_string()))
            .unwrap_or_default();
        for raw in body.split(['|', '\n']) {
            let candidate = raw.trim().trim_matches(['"', '\'']);
            if candidate.is_empty() {
                continue;
            }
            let Some(path) = resolve_existing(candidate) else {
                rejected.push(format!("{candidate}: cannot resolve"));
                continue;
            };
            if seen.contains(&path) {
                continue;
            }
            if !path.exists() {
                rejected.push(format!("{candidate}: not found"));
                continue;
            }
            if !path.is_file() {
                rejected.push(format!("{candidate}: not a file"));
                continue;
            }
            if is_secret(&path) {
                rejected.push(format!("{}: sensitive file, refused", file_name(&path)));
                continue;
            }
            if !path.starts_with(&base) {
                rejected.push(format!("{}: outside {}", file_name(&path), base.display()));
                continue;
            }
            let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            if limit > 0.0 && size as f64 > limit {
                rejected.push(format!(
                    "{}: {:.1} MB, over the {} MB limit",
                    file_name(&path),
                    size as f64 / (1024.0 * 1024.0),
                    general(max_mb)
                ));
                continue;
            }
            if files.len() >= MAX_FILES {
                rejected.push(format!(
                    "{}: only {MAX_FILES} files per reply",
                    file_name(&path)
                ));
                continue;
            }
            seen.push(path.clone());
            files.push(Outgoing { path, size });
        }
    }

    let cleaned = MARKER_LINE.replace_all(text, "").trim().to_string();
    (cleaned, files, rejected)
}

/// [`extract`] with the configured default size limit.
pub fn extract_default(text: &str, root: impl AsRef<Path>) -> (String, Vec<Outgoing>, Vec<String>) {
    extract(text, root, DEFAULT_MAX_MB)
}

/// Streaming: a half-written marker must not flash in the message.
pub fn hide_partial(text: &str, final_pass: bool) -> String {
    if final_pass {
        return MARKER_LINE.replace_all(text, "").trim().to_string();
    }
    let complete = MARKER_LINE.replace_all(text, "");
    PARTIAL_LINE
        .replace_all(&complete, "")
        .trim_end()
        .to_string()
}

/// A filename from a chat message, reduced to something safe to place on disk.
pub fn safe_name(name: &str) -> String {
    safe_name_or(name, "file")
}

pub fn safe_name_or(name: &str, fallback: &str) -> String {
    let base = basename(&name.replace('\\', "/"));
    let cleaned = SAFE_NAME.replace_all(&base, "_");
    let trimmed = cleaned.trim_matches(['.', '_', '-']);
    let cut: String = trimmed.chars().take(80).collect();
    if cut.is_empty() {
        fallback.to_string()
    } else {
        cut
    }
}

fn basename(name: &str) -> String {
    name.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("")
        .to_string()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `Path.expanduser().resolve(strict=False)`: absolute, symlinks resolved where they exist.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// A candidate the marker named, or `None` when even turning it absolute fails.
fn resolve_existing(candidate: &str) -> Option<PathBuf> {
    let path = paths::expand(candidate);
    match std::fs::canonicalize(&path) {
        Ok(canonical) => Some(canonical),
        // a path that is not there yet still resolves; only a real OS error is "cannot resolve"
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(resolve(&path)),
        Err(_) => None,
    }
}

/// True for a path a marker must never send, whatever the working directory is.
///
/// Containment in the cwd is not enough by itself: with `cwd = "~"` the home directory is the
/// working directory. These are the places a credential or the install's own configuration lives.
fn is_secret(path: &Path) -> bool {
    let config = resolve(&paths::config_dir());
    let live_config = resolve(&paths::home().join(".config/ompwire"));
    if path.starts_with(&config) || path.starts_with(&live_config) {
        return true;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if SECRET_FILES.contains(&name.as_str()) || name.ends_with(".env") {
        return true;
    }
    path.components().any(|component| {
        let part = component.as_os_str().to_string_lossy();
        SECRET_DIRS.contains(&part.as_ref())
    })
}

/// `{:g}` for the limits a config carries: 20, 1, 1.5.
fn general(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("{0}")]
    TooLarge(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Write an incoming document under `directory` and return where it landed.
pub fn save(
    raw: &[u8],
    name: &str,
    directory: impl AsRef<Path>,
    max_mb: f64,
) -> Result<PathBuf, SaveError> {
    let limit = max_mb.max(0.0) * 1024.0 * 1024.0;
    if limit > 0.0 && raw.len() as f64 > limit {
        return Err(SaveError::TooLarge(format!(
            "{:.1} MB, over the {} MB limit",
            raw.len() as f64 / (1024.0 * 1024.0),
            general(max_mb)
        )));
    }
    let directory = directory.as_ref();
    std::fs::create_dir_all(directory)?;
    let mut target = directory.join(safe_name(name));
    let stem = target
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let suffix = target
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let mut counter = 1;
    while target.exists() {
        target = directory.join(format!("{stem}-{counter}{suffix}"));
        counter += 1;
    }
    std::fs::write(&target, raw)?;
    Ok(target)
}

/// [`save`] with the configured default size limit.
pub fn save_default(
    raw: &[u8],
    name: &str,
    directory: impl AsRef<Path>,
) -> Result<PathBuf, SaveError> {
    save(raw, name, directory, DEFAULT_MAX_MB)
}

/// What the agent is told when an attachment arrives.
pub fn incoming_summary(path: &Path, mime: &str, caption: &str) -> String {
    incoming_summary_kind(path, mime, caption, "file", "")
}

/// `kind` names what landed (a photo, a video, a voice note); `facts` carries what the transport
/// already knows about it (duration, dimensions) so the agent does not have to probe for it.
pub fn incoming_summary_kind(
    path: &Path,
    mime: &str,
    caption: &str,
    kind: &str,
    facts: &str,
) -> String {
    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let mime = if mime.is_empty() {
        "unknown type"
    } else {
        mime
    };
    let parts: Vec<String> = [mime.to_string(), format!("{size} bytes"), facts.to_string()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    let detail = parts.join(", ");
    let mut detail = format!(
        "[{kind}] {} ({detail}) saved at {}",
        file_name(path),
        path.display()
    );
    if !caption.trim().is_empty() {
        detail.push_str(&format!("\ncaption: {}", caption.trim()));
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn workspace(sandbox: &Sandbox) -> PathBuf {
        let root = sandbox.path().join("work");
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn a_marker_becomes_a_file_and_leaves_the_text_alone() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let chart = work.join("chart.png");
        std::fs::write(&chart, vec![b'x'; 128]).unwrap();

        let (clean, files, rejected) = extract(
            &format!("here it is\n<<file: {}>>\nthanks", chart.display()),
            &work,
            20.0,
        );
        assert_eq!(clean, "here it is\n\nthanks");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, std::fs::canonicalize(&chart).unwrap());
        assert!(rejected.is_empty());
    }

    #[test]
    fn several_paths_in_one_marker() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let one = work.join("a.pdf");
        let two = work.join("b.csv");
        std::fs::write(&one, b"1").unwrap();
        std::fs::write(&two, b"2").unwrap();

        let (_, files, _) = extract(
            &format!("<<file: {} | {}>>", one.display(), two.display()),
            &work,
            20.0,
        );
        let names: Vec<String> = files.iter().map(|item| file_name(&item.path)).collect();
        assert_eq!(names, ["a.pdf", "b.csv"]);
    }

    #[test]
    fn a_path_outside_the_working_directory_is_refused() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let secret = sb.path().join("outside.txt");
        std::fs::write(&secret, "nope").unwrap();

        let (_, files, rejected) = extract(&format!("<<file: {}>>", secret.display()), &work, 20.0);
        assert!(files.is_empty());
        assert!(rejected[0].contains("outside"), "{rejected:?}");
    }

    #[test]
    fn a_credential_under_the_working_directory_is_refused() {
        // the live config runs with `cwd = "~"`, so containment alone admits every one of these
        let sb = Sandbox::new();
        let home = sb.path().join("home");
        let secrets = [
            ".ssh/id_rsa",
            ".git-credentials",
            ".aws/credentials",
            ".config/ompwire/gateways/main/.env",
            "notes.env",
        ];
        for secret in secrets {
            let path = home.join(secret);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "secret").unwrap();
            let (_, files, rejected) =
                extract(&format!("<<file: {}>>", path.display()), &home, 20.0);
            assert!(files.is_empty(), "{secret} was sent");
            assert!(
                rejected.iter().any(|reason| reason.contains("sensitive")),
                "{secret}: {rejected:?}"
            );
        }

        // an ordinary file in the same directory still goes
        let report = home.join("report.csv");
        std::fs::write(&report, "a,b").unwrap();
        let (_, files, _) = extract(&format!("<<file: {}>>", report.display()), &home, 20.0);
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn a_missing_file_is_named() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let (_, files, rejected) = extract(
            &format!("<<file: {}>>", work.join("ghost.png").display()),
            &work,
            20.0,
        );
        assert!(files.is_empty());
        assert!(rejected[0].contains("not found"));
    }

    #[test]
    fn a_directory_is_not_a_file() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let (_, files, rejected) = extract(&format!("<<file: {}>>", work.display()), &work, 20.0);
        assert!(files.is_empty());
        assert!(rejected[0].contains("not a file"));
    }

    #[test]
    fn the_size_limit_is_enforced() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let big = work.join("big.zip");
        std::fs::write(&big, vec![b'0'; 2 * 1024 * 1024]).unwrap();

        let (_, files, rejected) = extract(&format!("<<file: {}>>", big.display()), &work, 1.0);
        assert!(files.is_empty());
        assert!(rejected[0].contains("over the 1 MB limit"), "{rejected:?}");
    }

    #[test]
    fn only_five_files_per_reply() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        for index in 0..7 {
            std::fs::write(work.join(format!("{index}.txt")), index.to_string()).unwrap();
        }
        let body = (0..7)
            .map(|index| work.join(format!("{index}.txt")).display().to_string())
            .collect::<Vec<_>>()
            .join(" | ");

        let (_, files, rejected) = extract(&format!("<<file: {body}>>"), &work, 20.0);
        assert_eq!(files.len(), MAX_FILES);
        assert!(
            rejected
                .iter()
                .any(|reason| reason.contains("only 5 files")),
            "{rejected:?}"
        );
    }

    #[test]
    fn an_image_is_sent_as_a_photo_and_a_big_one_as_a_document() {
        let small = Outgoing {
            path: PathBuf::from("/w/shot.png"),
            size: 10,
        };
        let large = Outgoing {
            path: PathBuf::from("/w/huge.png"),
            size: 2 * 1024 * 1024,
        };
        assert!(small.as_photo_under(1));
        assert!(!large.as_photo_under(1));
        assert!(small.as_photo());
        assert!(
            !Outgoing {
                path: PathBuf::from("/w/notes.txt"),
                size: 10
            }
            .as_photo()
        );
    }

    #[test]
    fn a_half_written_marker_is_hidden_while_streaming() {
        assert_eq!(hide_partial("working\n<<file: /tmp/rep", false), "working");
        assert_eq!(
            hide_partial("working\n<<file: /tmp/report.pdf>>", false),
            "working"
        );
    }

    #[test]
    fn the_final_pass_strips_every_marker() {
        let text = "a\n<<file: /tmp/x>>\nb\n<<file: /tmp/y>>";
        assert_eq!(hide_partial(text, true), "a\n\nb");
    }

    #[test]
    fn a_path_mentioned_in_a_sentence_is_not_sent() {
        // Explaining the marker must not upload the file it names.
        let sb = Sandbox::new();
        let work = workspace(&sb);
        let report = work.join("report.pdf");
        std::fs::write(&report, b"x").unwrap();

        let text = format!(
            "kirim pakai `<<file: {}>>` di baris sendiri",
            report.display()
        );
        let (clean, files, rejected) = extract(&text, &work, 20.0);
        assert!(files.is_empty() && rejected.is_empty());
        assert!(clean.contains(&report.display().to_string()));
    }

    #[test]
    fn incoming_names_cannot_escape_the_directory() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("/tmp/report final.pdf"), "report_final.pdf");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("..."), "file");
    }

    #[test]
    fn a_long_name_is_cut() {
        assert!(
            safe_name(&format!("{}.txt", "a".repeat(400)))
                .chars()
                .count()
                <= 80
        );
    }

    #[test]
    fn saving_twice_does_not_overwrite() {
        let sb = Sandbox::new();
        let directory = sb.path().join("in");
        let first = save(b"one", "notes.txt", &directory, 20.0).unwrap();
        let second = save(b"two", "notes.txt", &directory, 20.0).unwrap();

        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
    }

    #[test]
    fn saving_over_the_limit_is_refused() {
        let sb = Sandbox::new();
        let directory = sb.path().join("in");
        let error = save(&vec![b'0'; 2 * 1024 * 1024], "big.bin", &directory, 1.0).unwrap_err();
        assert!(error.to_string().contains("over the 1 MB limit"), "{error}");
    }

    #[test]
    fn the_agent_is_told_where_the_file_landed() {
        let sb = Sandbox::new();
        let directory = sb.path().join("in");
        let target = save(b"hello", "data.csv", &directory, 20.0).unwrap();
        let summary = incoming_summary(&target, "text/csv", "monthly numbers");

        assert!(summary.contains("data.csv"));
        assert!(summary.contains(&target.display().to_string()));
        assert!(summary.contains("text/csv"));
        assert!(summary.contains("monthly numbers"));
    }

    #[test]
    fn a_media_summary_names_its_kind_and_facts() {
        let sb = Sandbox::new();
        let target = save(b"hello", "clip.mp4", sb.path().join("in"), 20.0).unwrap();
        let summary = incoming_summary_kind(&target, "", "", "video", "12s, 1080x1920");
        assert!(summary.starts_with("[video] clip.mp4 (unknown type, 5 bytes, 12s, 1080x1920)"));
        assert!(!summary.contains("caption"));
    }

    #[test]
    fn a_tilde_path_is_expanded() {
        let sb = Sandbox::new();
        let shot = sb.path().join("home").join("shot.png");
        std::fs::write(&shot, b"x").unwrap();

        let (_, files, rejected) = extract("<<file: ~/shot.png>>", sb.path().join("home"), 20.0);
        assert_eq!(files.len(), 1);
        assert_eq!(file_name(&files[0].path), "shot.png");
        assert!(rejected.is_empty(), "{rejected:?}");
    }

    #[test]
    fn a_marker_decorated_with_markdown_still_sends() {
        // A model that formats its reply must not lose the file.
        let sb = Sandbox::new();
        let work = workspace(&sb);
        std::fs::write(work.join("qr.png"), vec![b'x'; 64]).unwrap();
        let marker = format!("<<file: {}>>", work.join("qr.png").display());
        let wraps = [
            "**{}**", "__{}__", "*{}*", "_{}_", "`{}`", "***{}***", "~~{}~~", "# {}", "### {}",
            "> {}", "> - {}", "- {}", "* {}", "1. {}", "    {}",
        ];
        for wrap in wraps {
            let decorated = wrap.replace("{}", &marker);
            let (clean, files, rejected) = extract(&decorated, &work, 20.0);
            assert_eq!(files.len(), 1, "{decorated:?} -> {files:?}");
            assert!(rejected.is_empty(), "{decorated:?} -> {rejected:?}");
            assert!(
                !clean.contains("<<") && !clean.contains("qr.png"),
                "{decorated:?} -> {clean:?}"
            );
        }
    }

    #[test]
    fn a_marker_that_shares_its_line_with_prose_is_not_sent() {
        // Decoration is only decoration when the line is nothing but the marker.
        let sb = Sandbox::new();
        let work = workspace(&sb);
        std::fs::write(work.join("qr.png"), vec![b'x'; 64]).unwrap();
        let path = work.join("qr.png").display().to_string();
        for text in [
            format!("here is <<file: {path}>>"),
            format!("<<file: {path}>> is the path"),
            format!("- <<file: {path}>> is the path"),
            format!("> <<file: {path}>> is the path"),
        ] {
            let (_, files, _) = extract(&text, &work, 20.0);
            assert!(files.is_empty(), "{text:?} sent {files:?}");
        }
    }

    #[test]
    fn a_plain_marker_still_works() {
        let sb = Sandbox::new();
        let work = workspace(&sb);
        std::fs::write(work.join("qr.png"), vec![b'x'; 64]).unwrap();
        let (clean, files, _) =
            extract(&format!("<<file: {}/qr.png>>", work.display()), &work, 20.0);
        assert_eq!(files.len(), 1);
        assert_eq!(clean, "");
    }
}
