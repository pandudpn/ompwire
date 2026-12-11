//! Release notes grouped from the commits themselves.
//!
//! `gh release create --generate-notes` lists merged pull requests only, and most changes here go
//! straight to main. These notes are built from the main line instead: a merged pull request is one
//! entry linked to the pull request, its own commits folded into it; a commit made on main is one
//! entry linked to the commit. Subjects are parsed as conventional commits and grouped, and the
//! people who wrote the release are listed at the end, with first-time contributors called out.
//!
//!   cargo xtask notes --to v1.4.0
//!   cargo xtask notes --from v1.3.0 --to v1.4.0 --write RELEASE_NOTES.md
//!
//! A release can also speak in a person's voice: commit a SUMMARY.md with the release title and
//! a short version of what it brings, and --summary puts it above the generated body. The release
//! workflow snapshots the file when it cuts the release and the bump commit clears it, so one
//! release's words never speak for the next.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// Display order matters more than the alphabet: what a user must act on comes first.
const GROUPS: [(&str, &str); 11] = [
    ("breaking", "Breaking changes"),
    ("feat", "Features"),
    ("fix", "Fixes"),
    ("perf", "Performance"),
    ("refactor", "Refactoring"),
    ("docs", "Documentation"),
    ("test", "Tests"),
    ("ci", "Build and CI"),
    ("build", "Build and CI"),
    ("chore", "Chores"),
    ("other", "Other changes"),
];

// fields and records of `git log`, chosen so no subject or body can contain them
const FIELD: char = '\x1f';
const RECORD: char = '\x1e';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    pub name: String,
    pub email: String,
}

impl Author {
    fn bot(&self) -> bool {
        self.name.contains("[bot]") || self.email.contains("[bot]")
    }
}

#[derive(Debug, Clone)]
pub struct Commit {
    pub sha: String,
    pub kind: String,
    pub scope: String,
    pub text: String,
    pub references: Vec<u64>,
    /// the pull request this entry stands for; 0 for a commit made on main
    pub pull: u64,
    pub authors: Vec<Author>,
}

impl Commit {
    fn empty(sha: &str, pull: u64) -> Self {
        Commit {
            sha: sha.to_string(),
            kind: "other".to_string(),
            scope: String::new(),
            text: String::new(),
            references: Vec::new(),
            pull,
            authors: Vec::new(),
        }
    }
}

/// A conventional subject split into `type(scope)!: text`, or `None` when it is a plain subject.
fn conventional(subject: &str) -> Option<(&str, &str, bool, &str)> {
    let kind_len = subject
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .count();
    if kind_len == 0 {
        return None;
    }
    let kind = &subject[..kind_len];
    let mut rest = &subject[kind_len..];
    let mut scope = "";
    if let Some(after) = rest.strip_prefix('(') {
        let close = after.find(')')?;
        if close == 0 {
            return None;
        }
        scope = &after[..close];
        rest = &after[close + 1..];
    }
    let breaking = match rest.strip_prefix('!') {
        Some(after) => {
            rest = after;
            true
        }
        None => false,
    };
    // `: ` then at least one character: "feat:   " is a match whose text trims to ""
    let raw = rest.strip_prefix(": ")?;
    if raw.is_empty() || raw.contains('\n') {
        return None;
    }
    Some((kind, scope, breaking, raw.trim()))
}

/// `#123` references, ignoring the ones glued to a word or an entity (`&#39;`).
fn issue_numbers(subject: &str) -> Vec<u64> {
    let chars: Vec<char> = subject.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '#' {
            let preceded_by_word = index > 0
                && (chars[index - 1].is_alphanumeric()
                    || chars[index - 1] == '_'
                    || chars[index - 1] == '&');
            let digits = chars[index + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            if !preceded_by_word
                && digits > 0
                && let Ok(number) = chars[index + 1..index + 1 + digits]
                    .iter()
                    .collect::<String>()
                    .parse::<u64>()
            {
                found.push(number);
                index += 1 + digits;
                continue;
            }
        }
        index += 1;
    }
    found
}

struct Merge {
    number: u64,
    title: String,
}

/// `Merge pull request #9 from user/branch: title`
fn merge_subject(subject: &str) -> Option<Merge> {
    let rest = subject.strip_prefix("Merge pull request #")?;
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let number = rest[..digits].parse::<u64>().ok()?;
    let tail = &rest[digits..];
    if let Some(after) = tail.strip_prefix(" from ") {
        // `\S+` is greedy and backtracks: " from ana/feat: title" splits at the ':' inside the
        // token, and the last ':' wins when a token holds more than one.
        let token_end = after.find(char::is_whitespace).unwrap_or(after.len());
        for cut in (1..=token_end).rev() {
            if !after.is_char_boundary(cut) || (cut < token_end && !after[cut..].starts_with(':')) {
                continue;
            }
            if let Some(title) = title_after(&after[cut..]) {
                return Some(Merge { number, title });
            }
        }
        return None;
    }
    Some(Merge {
        number,
        title: title_after(tail)?,
    })
}

/// The optional `: title` that closes a merge subject.
fn title_after(rest: &str) -> Option<String> {
    match rest.strip_prefix(':') {
        Some(after) => {
            let trimmed = after.trim_start_matches(char::is_whitespace);
            (!trimmed.contains('\n')).then(|| trimmed.to_string())
        }
        None if rest.is_empty() => Some(String::new()),
        None => None,
    }
}

fn is_release_bump(subject: &str) -> bool {
    subject.starts_with("chore(release):") || subject.starts_with("Revert \"chore(release):")
}

pub fn parse(sha: &str, subject: &str, pull: u64) -> Commit {
    let mut commit = Commit::empty(sha, pull);
    match conventional(subject) {
        Some((kind, scope, breaking, text)) => {
            commit.kind = if breaking {
                "breaking".to_string()
            } else {
                kind.to_ascii_lowercase()
            };
            commit.scope = scope.trim().to_string();
            commit.text = text.trim().to_string();
        }
        None => commit.text = subject.trim().to_string(),
    }
    let references: BTreeSet<u64> = issue_numbers(subject)
        .into_iter()
        .filter(|number| *number != pull)
        .collect();
    commit.references = references.into_iter().collect();
    commit
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Everyone who wrote a commit in the revision range, in the order they first appear.
fn authors_of(root: &Path, revision: &str) -> Result<Vec<Author>, String> {
    let format = format!("%an{FIELD}%ae");
    let out = git(
        root,
        &["log", "--reverse", &format!("--format={format}"), revision],
    )?;
    let mut seen: Vec<(String, Author)> = Vec::new();
    for line in out.lines() {
        let (name, email) = line.split_once(FIELD).unwrap_or((line, ""));
        let key = email.to_lowercase();
        if !seen.iter().any(|(known, _)| *known == key) {
            seen.push((
                key,
                Author {
                    name: name.to_string(),
                    email: email.to_string(),
                },
            ));
        }
    }
    Ok(seen.into_iter().map(|(_, author)| author).collect())
}

/// The main line between two tags: one entry per commit made on main or pull request merged.
pub fn log(root: &Path, from_tag: &str, to_tag: &str) -> Result<Vec<Commit>, String> {
    let revision = if from_tag.is_empty() {
        to_tag.to_string()
    } else {
        format!("{from_tag}..{to_tag}")
    };
    let format = format!("%h{FIELD}%P{FIELD}%an{FIELD}%ae{FIELD}%s{FIELD}%b{RECORD}");
    let out = git(
        root,
        &[
            "log",
            "--first-parent",
            &format!("--format={format}"),
            &revision,
        ],
    )?;
    let mut commits = Vec::new();
    for record in out.split(RECORD) {
        let parts: Vec<&str> = record.trim_matches('\n').split(FIELD).collect();
        if parts.len() != 6 {
            continue;
        }
        let (sha, parents, name, email, subject, body) =
            (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
        if is_release_bump(subject) {
            continue;
        }
        let parents: Vec<&str> = parents.split_whitespace().collect();
        let commit = if let Some(merged) = merge_subject(subject) {
            if parents.len() != 2 {
                continue; // a merge that is not a pull request carries no change of its own
            }
            let title = body
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or(&merged.title);
            let mut commit = parse(
                sha,
                if title.is_empty() { subject } else { title },
                merged.number,
            );
            commit.authors = authors_of(root, &format!("{}..{}", parents[0], parents[1]))?;
            commit
        } else {
            if parents.len() > 1 {
                continue;
            }
            let mut commit = parse(sha, subject, 0);
            commit.authors = vec![Author {
                name: name.to_string(),
                email: email.to_string(),
            }];
            commit
        };
        commits.push(commit);
    }
    Ok(commits)
}

fn previous_tag(root: &Path, to_tag: &str) -> String {
    git(
        root,
        &["describe", "--tags", "--abbrev=0", &format!("{to_tag}^")],
    )
    .map(|out| out.trim().to_string())
    .unwrap_or_default()
}

/// Author emails already in the history the previous release shipped.
fn known_emails(root: &Path, from_tag: &str) -> Result<HashSet<String>, String> {
    if from_tag.is_empty() {
        return Ok(HashSet::new());
    }
    let out = git(root, &["log", "--format=%ae", from_tag])?;
    Ok(out.lines().map(str::to_lowercase).collect())
}

fn repo_slug(root: &Path) -> String {
    let Ok(url) = git(root, &["remote", "get-url", "origin"]) else {
        return String::new();
    };
    let url = url.trim();
    let rest = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest.to_string()
    } else if let Some(rest) = url.strip_prefix("https://") {
        match rest.split_once('@') {
            Some((credentials, tail)) if !credentials.is_empty() => {
                if let Some(tail) = tail.strip_prefix("github.com/") {
                    tail.to_string()
                } else {
                    return String::new();
                }
            }
            Some(_) => return String::new(),
            None => match rest.strip_prefix("github.com/") {
                Some(tail) => tail.to_string(),
                None => return String::new(),
            },
        }
    } else {
        return String::new();
    };
    slug_of(&rest)
}

fn slug_of(rest: &str) -> String {
    let mut parts = rest.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return String::new();
    };
    if owner.is_empty() || repo.is_empty() {
        return String::new();
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() {
        return String::new();
    }
    format!("{owner}/{repo}")
}

/// Run `gh` with a deadline: a hook that hangs must not hang the release.
fn gh_api(slug: &str, sha: &str) -> Option<String> {
    let args = [
        "api",
        &format!("repos/{slug}/commits/{sha}"),
        "--jq",
        ".author.login // \"\"",
    ];
    let mut child = Command::new("gh")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return None,
        }
    };
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    use std::io::Read as _;
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out.trim().to_string())
}

/// GitHub usernames by author email, looked up from one commit each author wrote.
///
/// An author GitHub cannot match to an account (or no network, or no gh) keeps their git name
/// in the notes, without the @ that would link the wrong person.
fn github_logins(root: &Path, commits: &[Commit], slug: &str) -> HashMap<String, String> {
    let mut logins = HashMap::new();
    if slug.is_empty() {
        return logins;
    }
    for commit in commits {
        for author in &commit.authors {
            let email = author.email.to_lowercase();
            if logins.contains_key(&email) || author.bot() {
                continue;
            }
            let revision = if commit.pull == 0 {
                commit.sha.clone()
            } else {
                format!("{}^2", commit.sha)
            };
            let login = git(
                root,
                &[
                    "-1",
                    "--fixed-strings",
                    &format!("--author=<{}>", author.email),
                    "--format=%H",
                    &revision,
                ],
            )
            .ok()
            .map(|sha| sha.trim().to_string())
            .filter(|sha| !sha.is_empty())
            .and_then(|sha| gh_api(slug, &sha))
            .unwrap_or_default();
            logins.insert(email, login);
        }
    }
    logins
}

pub fn render(
    commits: &[Commit],
    from_tag: &str,
    to_tag: &str,
    base: &str,
    logins: &HashMap<String, String>,
    known: &HashSet<String>,
) -> String {
    let link = |commit: &Commit| {
        if commit.pull != 0 {
            format!("[#{}]({base}/pull/{})", commit.pull, commit.pull)
        } else {
            format!("[{}]({base}/commit/{})", commit.sha, commit.sha)
        }
    };
    let who = |author: &Author| match logins.get(&author.email.to_lowercase()) {
        Some(login) if !login.is_empty() => format!("@{login}"),
        _ => author.name.clone(),
    };
    let entry = |commit: &Commit, scoped: bool| {
        let text = if scoped && !commit.scope.is_empty() {
            format!("**{}**: {}", commit.scope, commit.text)
        } else {
            commit.text.clone()
        };
        let mut credit = String::new();
        for author in commit.authors.iter().filter(|author| !author.bot()) {
            credit.push(' ');
            credit.push_str(&who(author));
        }
        let mut line = format!("- {text} ({}", link(commit));
        line.push_str(&credit);
        line.push(')');
        for number in &commit.references {
            line.push_str(&format!(", #{number}"));
        }
        line
    };

    let mut sections: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        match sections.iter_mut().find(|(kind, _)| *kind == commit.kind) {
            Some((_, group)) => group.push(index),
            None => sections.push((commit.kind.clone(), vec![index])),
        }
    }

    let mut lines: Vec<String> = Vec::new();
    for (kind, heading) in GROUPS {
        let Some(position) = sections.iter().position(|(name, _)| name == kind) else {
            continue;
        };
        let (_, group) = sections.remove(position);
        if group.is_empty() {
            continue;
        }
        lines.push(format!("### {heading}"));
        lines.push(String::new());
        lines.extend(group.into_iter().map(|index| entry(&commits[index], true)));
        lines.push(String::new());
    }

    // anything whose type is not in the table still belongs in the notes, in one section
    let leftover: Vec<usize> = sections
        .iter()
        .flat_map(|(_, group)| group.clone())
        .collect();
    if !leftover.is_empty() {
        lines.push("### Other changes".to_string());
        lines.push(String::new());
        lines.extend(
            leftover
                .into_iter()
                .map(|index| entry(&commits[index], false)),
        );
        lines.push(String::new());
    }

    // Oldest first, so a contribution is credited to the entry that brought the person in.
    let mut people: Vec<(String, &Author, usize)> = Vec::new();
    for (index, commit) in commits.iter().enumerate().rev() {
        for author in commit.authors.iter().filter(|author| !author.bot()) {
            let email = author.email.to_lowercase();
            if !people.iter().any(|(known, _, _)| *known == email) {
                people.push((email, author, index));
            }
        }
    }

    if !people.is_empty() {
        lines.push("### Contributors".to_string());
        lines.push(String::new());
        let mut names: Vec<String> = Vec::new();
        for (_, author, _) in &people {
            let name = who(author);
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names.sort_by_key(|name| name.to_lowercase());
        lines.extend(names.into_iter().map(|name| format!("- {name}")));
        lines.push(String::new());
    }
    if !from_tag.is_empty() {
        let newcomers: Vec<(&Author, usize)> = people
            .iter()
            .filter(|(email, _, _)| !known.contains(email))
            .map(|(_, author, index)| (*author, *index))
            .collect();
        if !newcomers.is_empty() {
            lines.push("### New contributors".to_string());
            lines.push(String::new());
            lines.extend(newcomers.into_iter().map(|(author, index)| {
                format!(
                    "- {} made their first contribution in {}",
                    who(author),
                    link(&commits[index])
                )
            }));
            lines.push(String::new());
        }
    }

    if !from_tag.is_empty() {
        lines.push(format!(
            "**Full changelog**: {base}/compare/{from_tag}...{to_tag}"
        ));
    }
    format!("{}\n", lines.join("\n").trim())
}

struct Options {
    from_tag: String,
    to_tag: String,
    out: String,
    summary: String,
}

fn options(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        from_tag: String::new(),
        to_tag: "HEAD".to_string(),
        out: String::new(),
        summary: String::new(),
    };
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let mut value = || -> Result<String, String> {
            match inline.clone() {
                Some(value) => Ok(value),
                None => rest
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{flag} needs a value")),
            }
        };
        match flag {
            "--from" => options.from_tag = value()?,
            "--to" => options.to_tag = value()?,
            "--write" => options.out = value()?,
            "--summary" => options.summary = value()?,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(options)
}

pub fn run(root: &Path, args: &[String]) -> Result<(), String> {
    let options = options(args)?;
    let from_tag = if options.from_tag.is_empty() {
        previous_tag(root, &options.to_tag)
    } else {
        options.from_tag.clone()
    };
    let commits = log(root, &from_tag, &options.to_tag)
        .map_err(|error| format!("git log failed: {error}"))?;
    let known = known_emails(root, &from_tag)?;
    if commits.is_empty() {
        return Err("no commits in range, refusing to publish empty notes".to_string());
    }

    let slug = repo_slug(root);
    let base = if slug.is_empty() {
        String::new()
    } else {
        format!("https://github.com/{slug}")
    };
    let logins = github_logins(root, &commits, &slug);
    let mut body = render(&commits, &from_tag, &options.to_tag, &base, &logins, &known);
    if !options.summary.is_empty()
        && let Ok(intro) = fs::read_to_string(&options.summary)
    {
        let intro = intro.trim();
        if !intro.is_empty() {
            body = format!("{intro}\n\n{body}");
        }
    }
    if options.out.is_empty() {
        println!("{body}");
    } else {
        fs::write(&options.out, &body).map_err(|error| format!("{}: {error}", options.out))?;
        println!(
            "wrote {} ({} entries, {} bytes)",
            options.out,
            commits.len(),
            body.chars().count()
        );
    }
    Ok(())
}

pub fn main(args: &[String]) -> Result<(), String> {
    run(&crate::version::repo_root(), args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    const BASE: &str = "https://github.com/o/r";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "xtask-notes-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("temp dir");
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str], who: &str) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("PATH", "/usr/bin:/bin:/usr/local/bin")
            .env("HOME", dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", who)
            .env(
                "GIT_AUTHOR_EMAIL",
                format!("{}@example.com", who.to_lowercase()),
            )
            .env("GIT_COMMITTER_NAME", who)
            .env(
                "GIT_COMMITTER_EMAIL",
                format!("{}@example.com", who.to_lowercase()),
            )
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repository with v1.0.0 by Ana, then commits on main, a merged pull request and a
    /// newcomer, a version bump and the revert of one.
    fn repo() -> TempDir {
        let dir = TempDir::new();
        let root = dir.path();
        let commit = |subject: &str, who: &str| {
            git(root, &["commit", "-q", "--allow-empty", "-m", subject], who)
        };
        git(root, &["init", "-q", "-b", "main"], "Ana");
        commit("feat: first", "Ana");
        git(root, &["tag", "v1.0.0"], "Ana");
        commit("fix(api): keep the token out of the log", "Ana");
        git(root, &["checkout", "-q", "-b", "feat/rpc"], "Ana");
        commit("feat(agent): talk over rpc", "Budi");
        commit("fix the rpc test", "Budi");
        git(root, &["checkout", "-q", "main"], "Ana");
        git(
            root,
            &[
                "merge",
                "-q",
                "--no-ff",
                "feat/rpc",
                "-m",
                "Merge pull request #9: talk over rpc\n\nfeat(agent): talk over rpc instead of acp",
            ],
            "Ana",
        );
        commit("chore(release): v1.1.0", "Ana");
        commit("Revert \"chore(release): v1.1.0\"", "Ana");
        git(root, &["tag", "v1.1.0"], "Ana");
        dir
    }

    fn logins(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(email, login)| ((*email).to_string(), (*login).to_string()))
            .collect()
    }

    fn section<'a>(body: &'a str, heading: &str) -> &'a str {
        body.split(heading)
            .nth(1)
            .expect("section")
            .split("###")
            .next()
            .expect("end")
    }

    #[test]
    fn a_merged_pull_request_is_one_entry_linked_to_it_and_its_author() {
        let dir = repo();
        let commits = log(dir.path(), "v1.0.0", "v1.1.0").expect("log");
        let body = render(
            &commits,
            "v1.0.0",
            "v1.1.0",
            BASE,
            &logins(&[("budi@example.com", "budi-gh")]),
            &HashSet::new(),
        );
        assert!(
            body.contains(
                "- **agent**: talk over rpc instead of acp ([#9](https://github.com/o/r/pull/9) @budi-gh)"
            ),
            "{body}"
        );
        // the pull request's own commits are folded into its entry, not listed again
        assert!(!body.contains("fix the rpc test"));
        // a commit on main credits its author too; one GitHub cannot match keeps the git name, no @
        assert!(body.contains("**api**: keep the token out of the log (["));
        let api = body
            .lines()
            .find(|line| line.contains("keep the token"))
            .expect("api line");
        assert!(api.ends_with(" Ana)"), "{api}");
        assert!(!api.contains("@Ana"));
    }

    #[test]
    fn a_version_bump_and_its_revert_stay_out_of_the_notes() {
        let dir = repo();
        let commits = log(dir.path(), "v1.0.0", "v1.1.0").expect("log");
        let texts: Vec<&str> = commits.iter().map(|commit| commit.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "talk over rpc instead of acp",
                "keep the token out of the log"
            ]
        );
    }

    #[test]
    fn everyone_who_wrote_the_release_is_credited_and_a_newcomer_called_out() {
        let dir = repo();
        let commits = log(dir.path(), "v1.0.0", "v1.1.0").expect("log");
        let known = known_emails(dir.path(), "v1.0.0").expect("known");
        let body = render(
            &commits,
            "v1.0.0",
            "v1.1.0",
            BASE,
            &logins(&[("budi@example.com", "budi-gh")]),
            &known,
        );
        let contributors = section(&body, "### Contributors");
        assert!(
            contributors
                .split_whitespace()
                .any(|name| name == "@budi-gh"),
            "{contributors}"
        );
        assert!(
            contributors.split_whitespace().any(|name| name == "Ana"),
            "{contributors}"
        );
        let newcomers = section(&body, "### New contributors");
        assert!(
            newcomers.contains("@budi-gh made their first contribution in [#9]"),
            "{newcomers}"
        );
        assert!(!newcomers.contains("Ana"), "{newcomers}");
    }

    #[test]
    fn a_bot_is_never_credited() {
        let mut commit = parse("abc1234", "fix: y", 0);
        commit.authors = vec![Author {
            name: "github-actions[bot]".into(),
            email: "41898282+github-actions[bot]@x".into(),
        }];
        let body = render(
            &[commit],
            "v1",
            "v2",
            BASE,
            &HashMap::new(),
            &HashSet::new(),
        );
        assert!(!body.contains("Contributors"));
    }

    #[test]
    fn the_first_release_names_no_newcomers() {
        let dir = repo();
        let commits = log(dir.path(), "", "v1.0.0").expect("log");
        let body = render(
            &commits,
            "",
            "v1.0.0",
            BASE,
            &HashMap::new(),
            &HashSet::new(),
        );
        assert!(body.contains("### Contributors"));
        assert!(!body.contains("New contributors"));
    }

    #[test]
    fn a_conventional_subject_is_split_into_type_scope_and_text() {
        let commit = parse("abc1234", "feat(gateway): add whatsapp transport", 0);
        assert_eq!(
            (
                commit.kind.as_str(),
                commit.scope.as_str(),
                commit.text.as_str()
            ),
            ("feat", "gateway", "add whatsapp transport")
        );
    }

    #[test]
    fn a_plain_subject_lands_in_other_changes() {
        let commit = parse("abc1234", "fix the thing by hand", 0);
        assert_eq!(commit.kind, "other");
        assert_eq!(commit.text, "fix the thing by hand");
    }

    #[test]
    fn a_bang_marks_breaking() {
        assert_eq!(
            parse("abc1234", "refactor(config)!: drop the old key", 0).kind,
            "breaking"
        );
    }

    #[test]
    fn issue_references_are_collected() {
        let commit = parse("abc1234", "fix(service): lock the unit (#12, #34)", 0);
        assert_eq!(commit.references, vec![12, 34]);
    }

    #[test]
    fn the_body_is_grouped_and_links_commits() {
        let commits = vec![
            parse("aaaaaaa", "feat(api): expose the status endpoint", 0),
            parse("bbbbbbb", "fix(logs): stop printing the token", 0),
            parse("ccccccc", "docs: rewrite the README", 0),
            parse("ddddddd", "ci(release): build once", 0),
        ];
        let body = render(
            &commits,
            "v1.2.2",
            "v1.2.3",
            BASE,
            &HashMap::new(),
            &HashSet::new(),
        );
        let headings: Vec<&str> = body
            .lines()
            .filter(|line| line.starts_with("### "))
            .collect();
        assert_eq!(
            headings,
            [
                "### Features",
                "### Fixes",
                "### Documentation",
                "### Build and CI"
            ]
        );
        assert!(body.contains("**api**: expose the status endpoint"));
        assert!(body.contains("https://github.com/o/r/commit/aaaaaaa"));
        assert!(body.trim_end().ends_with("compare/v1.2.2...v1.2.3"));
    }

    #[test]
    fn an_unknown_type_still_appears_once_under_other_changes() {
        let commits = vec![
            parse("abc1234", "wibble: something odd", 0),
            parse("def5678", "spike: throwaway branch work", 0),
        ];
        let body = render(
            &commits,
            "",
            "v1.0.0",
            BASE,
            &HashMap::new(),
            &HashSet::new(),
        );
        assert_eq!(body.matches("### Other changes").count(), 1);
        assert!(body.contains("something odd"));
        assert!(body.contains("throwaway branch work"));
    }

    #[test]
    fn a_scope_is_bold_and_a_plain_subject_is_not() {
        let scoped = render(
            &[parse("abc1234", "fix(x): y", 0)],
            "",
            "v1",
            "u",
            &HashMap::new(),
            &HashSet::new(),
        );
        let plain = render(
            &[parse("abc1234", "no prefix here", 0)],
            "",
            "v1",
            "u",
            &HashMap::new(),
            &HashSet::new(),
        );
        assert!(scoped.contains("- **x**: y"));
        assert!(plain.contains("- no prefix here"));
    }

    #[test]
    fn a_summary_file_is_prepended_to_the_written_notes() {
        let dir = repo();
        let summary = dir.path().join("SUMMARY.md");
        fs::write(&summary, "## The short version\n\n- personas per bot\n").expect("summary");
        let out = dir.path().join("RELEASE_NOTES.md");
        run(
            dir.path(),
            &[
                "--from".into(),
                "v1.0.0".into(),
                "--to".into(),
                "v1.1.0".into(),
                "--summary".into(),
                summary.display().to_string(),
                "--write".into(),
                out.display().to_string(),
            ],
        )
        .expect("notes");
        let body = fs::read_to_string(&out).expect("body");
        assert!(body.starts_with("## The short version"));
        assert!(body.find("personas per bot") < body.find("### Features"));
    }

    #[test]
    fn a_missing_summary_file_changes_nothing() {
        let dir = repo();
        let out = dir.path().join("RELEASE_NOTES.md");
        run(
            dir.path(),
            &[
                "--from".into(),
                "v1.0.0".into(),
                "--to".into(),
                "v1.1.0".into(),
                "--summary".into(),
                dir.path().join("absent.md").display().to_string(),
                "--write".into(),
                out.display().to_string(),
            ],
        )
        .expect("notes");
        assert!(
            !fs::read_to_string(&out)
                .expect("body")
                .contains("The short version")
        );
    }

    #[test]
    fn a_repository_slug_comes_from_either_remote_url() {
        assert_eq!(slug_of("pandudpn/ompwire"), "pandudpn/ompwire");
        assert_eq!(slug_of("pandudpn/ompwire.git"), "pandudpn/ompwire");
        assert_eq!(slug_of("owner/only"), "owner/only");
        assert_eq!(slug_of("owner/repo/extra"), "");
        assert_eq!(slug_of("/repo"), "");
    }

    #[test]
    fn a_merge_subject_carries_its_number_and_optional_title() {
        let merged = merge_subject("Merge pull request #9: talk over rpc").expect("merge");
        assert_eq!((merged.number, merged.title.as_str()), (9, "talk over rpc"));
        let branch =
            merge_subject("Merge pull request #9 from ana/feat: talk over rpc").expect("merge");
        assert_eq!((branch.number, branch.title.as_str()), (9, "talk over rpc"));
        let bare = merge_subject("Merge pull request #9 from ana/feat").expect("merge");
        assert_eq!((bare.number, bare.title.as_str()), (9, ""));
        assert!(merge_subject("Merge pull request #x").is_none());
    }

    #[test]
    fn issue_references_ignore_an_entity_and_a_glued_hash() {
        assert_eq!(issue_numbers("a &#39; b"), Vec::<u64>::new());
        assert_eq!(issue_numbers("x1#2"), Vec::<u64>::new());
        assert_eq!(issue_numbers("see #3").as_slice(), &[3]);
    }
}
