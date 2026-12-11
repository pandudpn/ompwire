//! One owner for the version number.
//!
//! `Cargo.toml` is the source of truth and `Cargo.lock` repeats it, so both files are written
//! together and a tag that disagrees with either one is refused. That is the whole point: the
//! number is typed once, here.
//!
//!   cargo xtask version show
//!   cargo xtask version bump patch
//!   cargo xtask version check v1.4.2

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

const MANIFEST: &str = "Cargo.toml";
const LOCKFILE: &str = "Cargo.lock";

#[derive(Debug)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: String,
}

impl Version {
    fn stable(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// `(major, minor, patch, prerelease)` from a tag or a bare version.
pub fn parse(tag: &str) -> Result<Version, String> {
    let value = tag.trim().trim_start_matches('v');
    let number = |text: &str| text.parse::<u64>().ok();
    let (core, pre) = match value.split_once('-') {
        Some((core, pre)) if valid_prerelease(pre) => (core, pre),
        Some(_) => return Err(not_a_version(tag)),
        None => (value, ""),
    };
    let mut parts = core.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(not_a_version(tag));
    };
    let (Some(major), Some(minor), Some(patch)) = (number(major), number(minor), number(patch))
    else {
        return Err(not_a_version(tag));
    };
    Ok(Version {
        major,
        minor,
        patch,
        pre: pre.to_string(),
    })
}

fn valid_prerelease(pre: &str) -> bool {
    !pre.is_empty()
        && pre
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

fn not_a_version(tag: &str) -> String {
    format!("not a version: {tag:?} (expected vMAJOR.MINOR.PATCH[-pre])")
}

/// The version in the files. The manifest is read first; a lock that drifted is still reported.
pub fn current(root: &Path) -> Result<(String, String), String> {
    let manifest = read(&root.join(MANIFEST))?;
    let declared = version_line(&manifest)
        .ok_or_else(|| format!("could not find the version line in {MANIFEST}"))?;
    let lock = read(&root.join(LOCKFILE))?;
    let locked = locked_version(&lock)
        .ok_or_else(|| format!("could not find the ompwire entry in {LOCKFILE}"))?;
    Ok((declared, locked))
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}

/// The first `version = "..."` line: `[package]` is the first table in the manifest.
fn version_line(manifest: &str) -> Option<String> {
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
}

/// The `version` of the `[[package]] name = "ompwire"` block in the lockfile.
fn locked_version(lock: &str) -> Option<String> {
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line == "name = \"ompwire\"" {
            let version = lines.next()?;
            return version
                .strip_prefix("version = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_string);
        }
    }
    None
}

/// The newest version tag, `v*` sorted by version. Empty when the repository has none.
pub fn latest_tag(root: &Path) -> String {
    let Ok(out) = git(root, &["tag", "--list", "v*", "--sort=-v:refname"]) else {
        return String::new();
    };
    out.lines()
        .map(str::trim)
        .find(|line| parse(line).is_ok())
        .unwrap_or_default()
        .to_string()
}

/// The next version from a bump kind, or the explicit version passed through.
pub fn next_version(root: &Path, bump: &str, from_tag: &str) -> Result<String, String> {
    let version = if !from_tag.is_empty() {
        parse(from_tag)?
    } else {
        let tag = latest_tag(root);
        let (manifest, _) = current(root)?;
        match (parse(&tag), parse(&manifest)) {
            // The manifest can be ahead of every tag: a release being prepared, or a version
            // bumped before its tag exists. Basing the bump on the older tag would write a lower
            // number over it, so the higher of the two is the base.
            (Ok(tag), Ok(declared)) => {
                if newer(&declared, &tag) {
                    declared
                } else {
                    tag
                }
            }
            (Ok(tag), Err(_)) => tag,
            (Err(_), Ok(declared)) => declared,
            (Err(tag_error), Err(manifest_error)) => {
                return Err(format!("{tag_error}; {manifest_error}"));
            }
        }
    };
    // A prerelease graduates by dropping the suffix, not by moving the number: v1.4.0-rc.2 plus
    // a patch bump is v1.4.0, which is what everyone expects a release candidate to become.
    if !version.pre.is_empty() && bump == "patch" {
        return Ok(version.stable());
    }
    Ok(match bump {
        "major" => format!("{}.0.0", version.major + 1),
        "minor" => format!("{}.{}.0", version.major, version.minor + 1),
        "patch" => format!("{}.{}.{}", version.major, version.minor, version.patch + 1),
        // an explicit version is passed through, so `bump` stays a choice and not a parser
        explicit => explicit.trim_start_matches('v').to_string(),
    })
}

/// Whether `a` is a later release than `b`; the same number as a prerelease sorts first.
fn newer(a: &Version, b: &Version) -> bool {
    let key = |version: &Version| {
        (
            version.major,
            version.minor,
            version.patch,
            version.pre.is_empty(),
        )
    };
    key(a) > key(b)
}

/// Write the manifest and the lock together; a half-written pair is the failure this prevents.
pub fn write(root: &Path, version: &str) -> Result<(), String> {
    let manifest_path = root.join(MANIFEST);
    let manifest = read(&manifest_path)?;
    let mut replaced = false;
    let mut updated = String::with_capacity(manifest.len());
    for line in manifest.split_inclusive('\n') {
        let (content, newline) = match line.strip_suffix('\n') {
            Some(content) => (content, "\n"),
            None => (line, ""),
        };
        if !replaced && content.starts_with("version = \"") {
            let _ = writeln!(updated, "version = \"{version}\"");
            if newline.is_empty() {
                updated.pop();
            }
            replaced = true;
        } else {
            updated.push_str(line);
        }
    }
    if !replaced && !manifest.contains(&format!("version = \"{version}\"")) {
        return Err(format!("could not find the version line in {MANIFEST}"));
    }
    fs::write(&manifest_path, updated).map_err(|error| error.to_string())?;

    let lock_path = root.join(LOCKFILE);
    let lock = read(&lock_path)?;
    let Some(updated) = retarget_lock(&lock, version) else {
        return Err(format!("could not find the ompwire entry in {LOCKFILE}"));
    };
    fs::write(&lock_path, updated).map_err(|error| error.to_string())
}

fn retarget_lock(lock: &str, version: &str) -> Option<String> {
    let mut updated = String::with_capacity(lock.len());
    let mut in_package = false;
    let mut replaced = false;
    for line in lock.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        if !replaced && in_package && content.starts_with("version = \"") {
            updated.push_str(&format!("version = \"{version}\""));
            if line.ends_with('\n') {
                updated.push('\n');
            }
            replaced = true;
        } else {
            updated.push_str(line);
        }
        if content == "name = \"ompwire\"" {
            in_package = true;
        } else if content.starts_with("[[") {
            in_package = false;
        }
    }
    replaced.then_some(updated)
}

/// Fail when the tag and the files disagree, which is the whole point.
pub fn check(root: &Path, tag: &str) -> Result<String, String> {
    let version = parse(tag)?;
    let wanted = if version.pre.is_empty() {
        version.stable()
    } else {
        format!("{}-{}", version.stable(), version.pre)
    };
    let (manifest, lock) = current(root)?;
    let mut problems = Vec::new();
    if manifest != wanted {
        problems.push(format!("{MANIFEST} says {manifest}"));
    }
    if lock != wanted {
        problems.push(format!("{LOCKFILE} says {lock}"));
    }
    if !problems.is_empty() {
        return Err(format!("tag {tag} does not match: {}", problems.join(", ")));
    }
    Ok(wanted)
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn repo_root() -> std::path::PathBuf {
    if let Ok(out) = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        && out.status.success()
    {
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !path.is_empty() {
            return std::path::PathBuf::from(path);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

pub fn main(args: &[String]) -> Result<(), String> {
    let Some(action) = args.first().map(String::as_str) else {
        return Err("usage: xtask version show|latest|bump <kind> [--from TAG]|check <tag>".into());
    };
    let root = repo_root();
    match action {
        "show" => {
            let (manifest, lock) = current(&root)?;
            println!("{manifest} ({MANIFEST}) / {lock} ({LOCKFILE})");
            Ok(())
        }
        "latest" => {
            println!("{}", latest_tag(&root));
            Ok(())
        }
        "check" => {
            let tag = args.get(1).ok_or("usage: xtask version check <tag>")?;
            println!("{}", check(&root, tag)?);
            Ok(())
        }
        "bump" => {
            let kind = args
                .get(1)
                .ok_or("usage: xtask version bump <kind> [--from TAG]")?;
            let mut from = String::new();
            let mut rest = args[2..].iter();
            while let Some(arg) = rest.next() {
                match arg.as_str() {
                    "--from" => {
                        from = rest.next().ok_or("--from needs a value")?.clone();
                    }
                    other => return Err(format!("unknown argument: {other}")),
                }
            }
            let version = next_version(&root, kind, &from)?;
            parse(&version)?; // refuse to write something we cannot parse back
            write(&root, &version)?;
            println!("{version}");
            Ok(())
        }
        other => Err(format!(
            "unknown action: {other} (expected show, latest, bump or check)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xtask-version-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("temp dir");
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The two files that carry the number, and nothing else.
    fn files() -> (TempDir, PathBuf) {
        let dir = TempDir::new();
        let root = dir.0.clone();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"ompwire\"\nversion = \"1.4.2\"\n\n[dependencies]\ntoml = \"0.9\"\n",
        )
        .expect("manifest");
        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"ompwire\"\nversion = \"1.4.2\"\ndependencies = [\n \"toml\",\n]\n",
        )
        .expect("lock");
        (dir, root)
    }

    /// Run git in the fixture with its own identity, so the host's config never leaks in.
    fn git(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("PATH", "/usr/bin:/bin:/usr/local/bin")
            .env("HOME", root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Ana")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn tagged(root: &Path, tag: &str) {
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "first"]);
        git(root, &["tag", tag]);
    }

    #[test]
    fn show_reads_both_files() {
        let (_dir, root) = files();
        let (manifest, lock) = current(&root).expect("current");
        assert_eq!((manifest.as_str(), lock.as_str()), ("1.4.2", "1.4.2"));
    }

    #[test]
    fn check_accepts_a_tag_that_matches() {
        let (_dir, root) = files();
        assert_eq!(check(&root, "v1.4.2").expect("matches"), "1.4.2");
    }

    #[test]
    fn check_refuses_a_tag_that_does_not() {
        let (_dir, root) = files();
        let error = check(&root, "v1.4.3").expect_err("refused");
        assert!(error.contains("Cargo.toml says 1.4.2"), "{error}");
    }

    #[test]
    fn a_file_that_drifted_is_named() {
        let (_dir, root) = files();
        fs::write(
            root.join("Cargo.lock"),
            "[[package]]\nname = \"ompwire\"\nversion = \"0.0.1\"\n",
        )
        .expect("lock");
        let error = check(&root, "v1.4.2").expect_err("refused");
        assert!(error.contains("Cargo.lock says 0.0.1"), "{error}");
    }

    #[test]
    fn bump_writes_both_files_together() {
        let (_dir, root) = files();
        let version = next_version(&root, "patch", "v1.4.2").expect("next");
        write(&root, &version).expect("write");
        let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("manifest");
        let lock = fs::read_to_string(root.join("Cargo.lock")).expect("lock");
        assert!(manifest.contains("version = \"1.4.3\""));
        assert!(
            manifest.contains("toml = \"0.9\""),
            "the rest of the manifest is untouched"
        );
        assert!(lock.contains("name = \"ompwire\"\nversion = \"1.4.3\""));
        assert!(
            lock.starts_with("version = 4\n\n[[package]]"),
            "the lock keeps its shape"
        );
    }

    #[test]
    fn next_version_moves_the_number_it_was_asked_to() {
        let (_dir, root) = files();
        let cases = [
            ("patch", "1.4.3"),
            ("minor", "1.5.0"),
            ("major", "2.0.0"),
            ("2.1.0-rc.1", "2.1.0-rc.1"),
        ];
        for (kind, expected) in cases {
            assert_eq!(
                next_version(&root, kind, "v1.4.2").expect("next"),
                expected,
                "{kind}"
            );
        }
    }

    #[test]
    fn a_patch_bump_graduates_a_prerelease_instead_of_moving_the_number() {
        let (_dir, root) = files();
        assert_eq!(
            next_version(&root, "patch", "v1.4.0-rc.2").expect("next"),
            "1.4.0"
        );
        assert_eq!(
            next_version(&root, "minor", "v1.4.0-rc.2").expect("next"),
            "1.5.0"
        );
    }

    #[test]
    fn a_prerelease_tag_is_parsed_but_not_confused_with_stable() {
        let version = parse("v1.4.2-rc.1").expect("prerelease");
        assert_eq!((version.major, version.minor, version.patch), (1, 4, 2));
        assert_eq!(version.pre, "rc.1");
        assert_eq!(parse("v1.4.2").expect("stable").pre, "");
    }

    #[test]
    fn nonsense_is_refused() {
        let error = parse("v1.4").expect_err("refused");
        assert!(error.contains("not a version"), "{error}");
    }

    #[test]
    fn bump_without_a_base_reads_the_files() {
        let (_dir, root) = files();
        assert_eq!(next_version(&root, "minor", "").expect("next"), "1.5.0");
    }

    #[test]
    fn a_manifest_ahead_of_the_newest_tag_is_not_downgraded() {
        let (_dir, root) = files();
        tagged(&root, "v1.4.0");
        assert_eq!(next_version(&root, "patch", "").expect("next"), "1.4.3");
    }

    #[test]
    fn a_tag_ahead_of_the_manifest_is_the_base() {
        let (_dir, root) = files();
        tagged(&root, "v1.5.0");
        assert_eq!(next_version(&root, "patch", "").expect("next"), "1.5.1");
    }
}
