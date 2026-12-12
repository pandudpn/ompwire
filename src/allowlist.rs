//! Which shell commands may run without a human.
//!
//! With `approval_mode = write`, omp sends a permission request for every shell command. Gating a
//! `git log` behind a button trains the person to tap Allow without reading, which is worse than not
//! asking at all. This module names the commands that cannot change the machine, so the gate stays
//! where it matters: anything that writes, deletes, deploys, or runs a pipeline that does.
//!
//! The rule is narrow, but not so narrow that ordinary inspection trips it. Real turns ask for
//! `ls ... 2>/dev/null`, `find ... -printf '%s %p\n' | sort`, `git log && git status`. Those read.
//! So the command is tokenised rather than pattern-matched: a pipeline is read-only when every
//! command in it is, a chain is read-only when every link is, and a redirect is allowed only when it
//! throws output away.

/// First words that identify a command that only reads. Tuples mean "this verb, then this one".
const READ_ONLY: &[&[&str]] = &[
    &["ls"],
    &["cat"],
    &["head"],
    &["tail"],
    &["rg"],
    &["grep"],
    &["find"],
    &["wc"],
    &["stat"],
    &["du"],
    &["df"],
    &["tree"],
    &["file"],
    &["which"],
    &["whereis"],
    &["ps"],
    &["pgrep"],
    &["uname"],
    &["uptime"],
    &["free"],
    &["id"],
    &["hostname"],
    &["date"],
    &["pwd"],
    &["whoami"],
    &["echo"],
    &["jq"],
    &["sort"],
    &["uniq"],
    &["cut"],
    &["tr"],
    &["diff"],
    &["column"],
    &["basename"],
    &["dirname"],
    &["realpath"],
    &["git", "status"],
    &["git", "log"],
    &["git", "diff"],
    &["git", "show"],
    &["git", "branch"],
    &["git", "remote"],
    &["git", "rev-parse"],
    &["git", "ls-files"],
    &["git", "describe"],
    &["git", "blame"],
    &["git", "shortlog"],
    &["git", "config", "--get"],
    &["git", "count-objects"],
    &["gh", "repo", "view"],
    &["gh", "repo", "list"],
    &["gh", "pr", "view"],
    &["gh", "pr", "list"],
    &["gh", "pr", "diff"],
    &["gh", "issue", "view"],
    &["gh", "issue", "list"],
    &["gh", "run", "view"],
    &["gh", "run", "list"],
    &["gh", "api"],
    &["kubectl", "get"],
    &["kubectl", "describe"],
    &["kubectl", "logs"],
    &["kubectl", "top"],
    &["docker", "ps"],
    &["docker", "images"],
    &["docker", "logs"],
    &["docker", "inspect"],
    &["docker", "stats"],
    &["systemctl", "status"],
    &["systemctl", "list-units"],
    &["systemctl", "list-timers"],
    &["systemctl", "show"],
    &["journalctl"],
    &["omp", "--version"],
    &["omp", "--help"],
];

/// Flags that turn a read into a write, or start another command; find's own file-writing outputs
/// are here too.
const WRITE_FLAGS: &[&str] = &[
    "-exec",
    "-execdir",
    "-delete",
    "-ok",
    "-okdir",
    "-i",
    "--in-place",
    "-fprint",
    "-fprint0",
    "-fprintf",
    "-fls",
];

/// Per command, because the same flag means different things: `journalctl --output` picks a display
/// format, `git log --output` and `sort --output` write a file.
const COMMAND_WRITE_FLAGS: &[(&str, &[&str])] = &[
    ("sort", &["-o", "--output"]),
    ("git", &["--output", "--ext-diff", "--textconv"]),
    // --pre runs the given program on every file searched
    ("rg", &["--pre", "--pre-glob", "--search-zip", "-z"]),
    (
        "journalctl",
        &[
            "--vacuum-size",
            "--vacuum-files",
            "--vacuum-time",
            "--rotate",
            "--flush",
            "--sync",
            "--relinquish-var",
            "--smart-relinquish-var",
            "--setup-keys",
        ],
    ),
];

/// `git branch` / `git remote` are read-only for status, but these words mutate.
const GIT_MUTATING: &[&str] = &[
    "-d",
    "-D",
    "-m",
    "-M",
    "-c",
    "-C",
    "--delete",
    "--move",
    "--copy",
    "--set-upstream-to",
    "-u",
    "add",
    "remove",
    "rm",
    "rename",
    "set-url",
    "prune",
    "set-head",
    "set-branches",
];

/// gh api is read-only only when it is not given a method or a field.
const GH_WRITE_FLAGS: &[&str] = &["-X", "--method", "-f", "-F", "--input", "--field"];

/// Syntax that can hide a second, unexamined command.
const BAD_SYNTAX: &[&str] = &["$(", "`", "<<", "xargs", "eval", "sh -c", "bash -c", "sudo"];

/// Characters the lexer groups into a run and hands back as one token. A run this module does not
/// know is not a word: bash may still give it a meaning.
const PUNCTUATION: &[char] = &['|', '&', ';', '<', '>'];

const SEPARATORS: &[&str] = &["|", "|&", "||", "&&", ";", "&"];
const REDIRECTS: &[&str] = &[">", ">>", ">|", "<", "<>", "&>", "&>>", ">&"];

/// `--output=/tmp/x` is the flag `--output`; matching the whole word missed that form.
fn flag(word: &str) -> &str {
    if word.starts_with('-') {
        word.split_once('=').map(|(head, _)| head).unwrap_or(word)
    } else {
        word
    }
}

fn has(words: &[String], flags: &[&str]) -> bool {
    words.iter().any(|word| flags.contains(&flag(word)))
}

fn reads(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return true;
    };
    let rest = &words[1..];
    if has(rest, WRITE_FLAGS) {
        return false;
    }
    if let Some((_, flags)) = COMMAND_WRITE_FLAGS
        .iter()
        .find(|(command, _)| command == first)
        && has(rest, flags)
    {
        return false;
    }
    if words.len() >= 2 && first == "gh" && words[1] == "api" && has(&words[2..], GH_WRITE_FLAGS) {
        return false;
    }
    let mutating_git = words.len() >= 2
        && first == "git"
        && (words[1] == "branch" || words[1] == "remote")
        && has(&words[2..], GIT_MUTATING);
    if mutating_git {
        return false;
    }
    READ_ONLY.iter().any(|prefix| {
        words.len() >= prefix.len()
            && prefix
                .iter()
                .zip(words.iter())
                .all(|(expected, word)| expected == word)
    })
}

/// True when the command as written cannot change anything.
pub fn is_read_only(command: &str) -> bool {
    let text = command.trim();
    if text.is_empty() {
        return false;
    }
    if BAD_SYNTAX.iter().any(|bad| text.contains(bad)) {
        return false;
    }
    let Ok(tokens) = tokens(text) else {
        return false;
    };
    let mut words: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        if REDIRECTS.contains(&token) {
            index += 1;
            let target = tokens.get(index).map(String::as_str).unwrap_or("");
            // `2>/dev/null` arrives as ["2", ">", "/dev/null"]. `2>&1` arrives as ["2", ">&", "1"]:
            // a numeric target duplicates a file descriptor instead of opening a file, and `>-`
            // closes one. Both throw output rather than keep it.
            if token == ">&"
                && (target == "-"
                    || (!target.is_empty() && target.chars().all(|ch| ch.is_ascii_digit())))
            {
                index += 1;
                continue;
            }
            // The same duplication written apart: `2> &1` as ["2", ">", "&", "1"].
            if target == "&" {
                index += 2;
                continue;
            }
            if target != "/dev/null" {
                return false; // writing somewhere real
            }
            index += 1;
            continue;
        }
        if SEPARATORS.contains(&token) {
            if token == "&" {
                return false; // backgrounding hides the next command
            }
            if !reads(&words) {
                return false;
            }
            words.clear();
            index += 1;
            continue;
        }
        if token.starts_with('(') || token.starts_with(')') {
            return false;
        }
        // A punctuation run the tables above do not name is not an argument: bash may read it as
        // a separator or a redirect this module has never seen.
        if !token.is_empty() && token.chars().all(|ch| PUNCTUATION.contains(&ch)) {
            return false;
        }
        words.push(token.to_string());
        index += 1;
    }
    reads(&words)
}

/// Python's `shlex.shlex(text, posix=True, punctuation_chars="|&;<>")` with `whitespace_split`:
/// punctuation runs become their own tokens, quotes group, `#` starts a comment. `Err` on an
/// unbalanced quote or a trailing backslash, which is what Python raises as `ValueError`.
fn tokens(text: &str) -> Result<Vec<String>, ()> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut index = 0;
    // ' ' whitespace, 'a' a word, 'c' punctuation, '"' inside double quotes, '\'' single quotes,
    // '\\' an escaped character (the string holds the state to return to)
    let mut state: char = ' ';
    let mut escaped_state: char = ' ';
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        match state {
            ' ' => {
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '#' {
                    skip_line(&chars, &mut index);
                    continue;
                }
                if ch == '\\' {
                    escaped_state = 'a';
                    state = '\\';
                    continue;
                }
                if ch == '\'' || ch == '"' {
                    // an empty quoted token still exists: `""` is a word, not nothing
                    quoted = true;
                    state = ch;
                    continue;
                }
                if PUNCTUATION.contains(&ch) {
                    token.push(ch);
                    state = 'c';
                    continue;
                }
                token.push(ch);
                state = 'a';
            }
            'a' | 'c' => {
                if ch.is_whitespace() {
                    state = ' ';
                    if !token.is_empty() || quoted {
                        out.push(std::mem::take(&mut token));
                        quoted = false;
                    }
                    continue;
                }
                if ch == '#' {
                    skip_line(&chars, &mut index);
                    state = ' ';
                    if !token.is_empty() || quoted {
                        out.push(std::mem::take(&mut token));
                        quoted = false;
                    }
                    continue;
                }
                if state == 'c' {
                    if PUNCTUATION.contains(&ch) {
                        token.push(ch);
                        continue;
                    }
                    // the run ended: emit it, and let this character start the next token
                    out.push(std::mem::take(&mut token));
                    state = ' ';
                    index -= 1;
                    continue;
                }
                if ch == '\'' || ch == '"' {
                    state = ch;
                    continue;
                }
                if ch == '\\' {
                    escaped_state = 'a';
                    state = '\\';
                    continue;
                }
                if PUNCTUATION.contains(&ch) {
                    out.push(std::mem::take(&mut token));
                    state = ' ';
                    index -= 1;
                    continue;
                }
                token.push(ch);
            }
            quote @ ('\'' | '"') => {
                if ch == quote {
                    state = 'a';
                    continue;
                }
                if ch == '\\' && quote == '"' {
                    escaped_state = quote;
                    state = '\\';
                    continue;
                }
                token.push(ch);
            }
            '\\' => {
                // In posix shells only the quote itself or the escape character may be escaped
                // within quotes; anything else keeps the backslash.
                if escaped_state == '"' && ch != '\\' && ch != '"' {
                    token.push('\\');
                }
                token.push(ch);
                state = escaped_state;
            }
            _ => unreachable!("lexer state {state:?}"),
        }
    }
    match state {
        '\\' => return Err(()),       // no escaped character
        '\'' | '"' => return Err(()), // no closing quotation
        _ => {}
    }
    if !token.is_empty() || quoted {
        out.push(token);
    }
    Ok(out)
}

fn skip_line(chars: &[char], index: &mut usize) {
    while *index < chars.len() && chars[*index] != '\n' {
        *index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_that_cannot_change_anything_run_without_a_button() {
        let cases: &[(&str, bool)] = &[
            // reads that real turns ask for, and that nobody should have to approve
            ("ls -d ~/ompwire ~/*/ompwire 2>/dev/null", true),
            ("find src -name '*.py' -printf '%s %p\\n' | sort -n", true),
            ("awk 'BEGIN{system(\"rm -rf /tmp/x\")}'", false),
            ("sort -o out.txt in.txt", false),
            ("find . -fprint files.txt", false),
            ("git branch -D main", false),
            ("git branch --show-current", true),
            ("git remote add origin https://x", false),
            ("git remote -v", true),
            ("git log --oneline -5 && git status --short", true),
            ("git log --oneline 2>&1 | head", true),
            ("gh repo view acme/infra-deploy-prod", true),
            ("gh api repos/acme/infra-deploy-prod", true),
            ("kubectl get pods -n prod-workloads", true),
            ("cat README.md | head -20", true),
            // anything that writes, deletes, deploys, or hides a second command
            ("gh repo clone acme/other ~/x", false),
            ("rm -rf /tmp/x", false),
            ("echo hi > hasil.txt", false),
            ("cat a > b.txt", false),
            ("find . -name x -delete", false),
            ("find . -name x -exec rm {} +", false),
            ("git log && git checkout main", false),
            ("sed -i s/a/b/ file", false),
            ("kubectl apply -f x.yaml", false),
            ("docker run -d nginx", false),
            ("gh api -X POST repos/x", false),
            ("ls | xargs rm", false),
            ("cat x | sh", false),
            ("git log & sleep 1", false),
            ("sudo systemctl restart x", false),
            ("ls $(rm -rf /tmp/x)", false),
            // a heredoc, an empty command
            ("cat <<'EOF' > x", false),
            ("", false),
            ("   ", false),
        ];
        for (command, expected) in cases {
            assert_eq!(is_read_only(command), *expected, "{command}");
        }
    }

    #[test]
    fn a_flag_written_with_equals_is_still_a_write() {
        for command in [
            "git log --output=/tmp/x",
            "git diff --output=/tmp/x",
            "sort --output=/tmp/x f",
            "rg --pre=touch x",
            "rg --pre touch x",
            "journalctl --vacuum-time=1s",
            "gh api repos/x --method=POST",
        ] {
            assert!(!is_read_only(command), "{command}");
        }
    }

    #[test]
    fn display_flags_named_like_writes_stay_read_only() {
        for command in [
            "journalctl -u ompwire --output=short-precise -n 20",
            "git log --oneline -5",
            "rg -n foo src",
            "sort -n f",
        ] {
            assert!(is_read_only(command), "{command}");
        }
    }

    #[test]
    fn quoting_groups_words_and_hides_punctuation() {
        assert_eq!(
            tokens("echo 'a | b' \"c && d\"").unwrap(),
            ["echo", "a | b", "c && d"]
        );
        assert_eq!(
            tokens("ls 2>/dev/null").unwrap(),
            ["ls", "2", ">", "/dev/null"]
        );
        assert_eq!(
            tokens("git log && git status").unwrap(),
            ["git", "log", "&&", "git", "status"]
        );
        assert_eq!(tokens("a 2>&1").unwrap(), ["a", "2", ">&", "1"]);
        assert_eq!(tokens("cmd #comment").unwrap(), ["cmd"]);
    }

    #[test]
    fn run_tokens_are_classified_and_unknown_punctuation_fails_closed() {
        // `|&`, `&>`, `&>>` and `>&` are bash run-tokens. A lexer that hands them back as one
        // token must not let them pass as an argument of the first verb.
        for command in [
            "ls |& bash evil.sh",
            "cat a &> /home/pandu/out",
            "ls |& tee target",
            "echo x >& file",
            "ls &>> /home/pandu/out",
            "ls |& rm -rf /home/pandu/x",
            // punctuation this table has never heard of is not a word either
            "ls ||& rm -rf x",
            "ls &&& rm -rf x",
            "ls >>| x",
        ] {
            assert!(!is_read_only(command), "{command}");
        }
        for command in [
            "ls -la &> /dev/null",
            "ls -la &>> /dev/null",
            "echo hi >&2",
            "git log --oneline 2>&1 | head",
            "git log |& head",
        ] {
            assert!(is_read_only(command), "{command}");
        }
    }

    #[test]
    fn an_unbalanced_quote_is_not_read_only() {
        assert!(tokens("echo 'unterminated").is_err());
        assert!(!is_read_only("echo 'unterminated"));
        assert!(!is_read_only("echo dangling\\"));
    }
}
