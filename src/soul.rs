//! SOUL.md: the persona one gateway (or `ompwire chat`) speaks with.
//!
//! The wizard asks what persona the person wants, has the agent draft SOUL.md from that one line,
//! prints the draft, and writes the file only after the person accepts it. Generation runs `omp -p`
//! with every tool disabled and stdin closed, so it can never stop to ask for an approval.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::catalog::{CaptureError, capture_with_timeout};
use crate::config::SOUL_FILENAME;
use crate::paths;

/// a measured draft on omniroute/chat took about 140s; a slow model must not fall back to the
/// template just for being slow
pub const GENERATE_TIMEOUT: Duration = Duration::from_secs(300);

pub const TEMPLATE: &str = "<!--
SOUL.md: the persona this bot speaks with. Whatever you write below this comment is added to the
agent's system prompt, ahead of the chat-format rules. HTML comments like this one are dropped.
An empty file means no persona. Changes apply when the agent process next starts.
-->
";

pub const PROMPT: &str =
    "Write a SOUL.md file: the persona a chat assistant speaks with. It is appended to the
assistant's system prompt, so write it in second person (\"You are ...\").

The person describes the persona they want as: {description}

Cover, in short markdown sections: who the assistant is, its tone, how it handles questions and
disagreement, and what it avoids. Keep it under 250 words. Do not describe output formatting
(code blocks, markdown), another rule handles that. Reply with the file content only, no preamble.";

static FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*```[\w-]*\s*\n(.*?)\n\s*```\s*$").unwrap());

#[derive(Debug, Clone, thiserror::Error)]
pub enum SoulError {
    #[error("no answer within {0}s")]
    Timeout(u64),
    #[error("{0}")]
    Failed(String),
}

/// Drop the ```markdown fence a chat model tends to wrap a whole file in.
pub fn strip_fences(text: &str) -> String {
    let text = text.trim();
    match FENCE.captures(text) {
        Some(caps) => caps[1].trim().to_string(),
        None => text.to_string(),
    }
}

fn prompt(description: &str) -> String {
    PROMPT.replace("{description}", description)
}

/// One read-only agent turn that drafts SOUL.md.
pub fn generate(
    description: &str,
    model: &str,
    command: &str,
    timeout: Duration,
) -> Result<String, SoulError> {
    let mut argv = vec![
        command.to_string(),
        "-p".into(),
        "--no-tools".into(),
        "--no-lsp".into(),
        "--no-session".into(),
    ];
    if !model.is_empty() {
        argv.push(format!("--model={model}"));
    }
    argv.push(prompt(description.trim()));
    let captured = match capture_with_timeout(&argv, timeout) {
        Ok(captured) => captured,
        Err(CaptureError::Timeout) => return Err(SoulError::Timeout(timeout.as_secs())),
        Err(CaptureError::Spawn(err)) => return Err(SoulError::Failed(err.to_string())),
    };
    let draft = strip_fences(&captured.stdout);
    if captured.code != Some(0) || draft.is_empty() {
        let stderr = captured.stderr.trim();
        let detail = stderr.lines().last().map(str::to_string);
        let code = captured.code.unwrap_or(-1);
        return Err(SoulError::Failed(
            detail.unwrap_or_else(|| format!("exit code {code}")),
        ));
    }
    Ok(draft)
}

pub fn write(state_dir: &Path, text: &str) -> io::Result<PathBuf> {
    let path = paths::expand(state_dir).join(SOUL_FILENAME);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, format!("{}\n", text.trim_end()))?;
    Ok(path)
}

/// Ask for a persona, show the drafted SOUL.md, write it only once accepted.
///
/// y writes the draft, r redrafts (optionally with a correction), n writes the empty template.
/// A failed draft also falls back to the template, so the gateway is never blocked on it.
/// An existing SOUL.md is left alone unless the person asks to replace it.
pub fn wizard(state_dir: &Path, model: &str) {
    let mut ask = stdin_ask;
    let draft = |description: &str, chosen: &str| {
        generate(description, chosen, "omp", GENERATE_TIMEOUT).map_err(|err| err.to_string())
    };
    wizard_with(state_dir, model, &mut ask, &draft);
}

/// The wizard with its two questions injected, so a test answers them without a terminal.
pub fn wizard_with(
    state_dir: &Path,
    model: &str,
    ask: &mut dyn FnMut(&str) -> Option<String>,
    draft_with: &dyn Fn(&str, &str) -> Result<String, String>,
) -> Option<PathBuf> {
    let mut ask = |text: &str| ask(text).unwrap_or_default();
    let path = paths::expand(state_dir).join(SOUL_FILENAME);
    let keep = path.is_file() && {
        let answer = ask(&format!(
            "\n{} already exists. replace it? [y/N]: ",
            path.display()
        ));
        !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
    };
    if keep {
        println!("ok   keeping {}", path.display());
        return Some(path);
    }
    let mut description = ask("\npersona for this bot, in your own words (empty = skip): ")
        .trim()
        .to_string();
    if description.is_empty() {
        return template(state_dir, "skipped");
    }
    loop {
        let chosen = if model.is_empty() {
            "the agent default model"
        } else {
            model
        };
        println!("--   drafting SOUL.md with {chosen}...");
        let draft = match draft_with(&description, model) {
            Ok(draft) => draft,
            Err(err) => {
                println!("warn could not draft SOUL.md: {err}");
                return template(state_dir, "draft failed");
            }
        };
        println!("\n{}\n{draft}\n{}", "-".repeat(60), "-".repeat(60));
        let choice = ask("write this SOUL.md? [y]es / [r]edraft / [n]o: ")
            .trim()
            .to_lowercase();
        if matches!(choice.as_str(), "y" | "yes") {
            match write(state_dir, &draft) {
                Ok(written) => {
                    println!("ok   persona written: {}", written.display());
                    return Some(written);
                }
                Err(err) => {
                    eprintln!("warn could not write SOUL.md: {err}");
                    return None;
                }
            }
        }
        if matches!(choice.as_str(), "r" | "redraft") {
            let fix = ask("what should change? (empty = just try again): ")
                .trim()
                .to_string();
            if !fix.is_empty() {
                description = format!("{description}\nRevision requested: {fix}");
            }
            continue;
        }
        return template(state_dir, "not accepted");
    }
}

fn template(state_dir: &Path, reason: &str) -> Option<PathBuf> {
    match write(state_dir, TEMPLATE) {
        Ok(written) => {
            println!(
                "--   {reason}: empty template written to {}, edit it any time",
                written.display()
            );
            Some(written)
        }
        Err(err) => {
            eprintln!("warn could not write SOUL.md: {err}");
            None
        }
    }
}

/// A terminal question; no terminal (a pipe, a test, a service) reads as "no answer".
fn stdin_ask(prompt: &str) -> Option<String> {
    use io::Write;
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::cell::RefCell;

    struct Answers(std::vec::IntoIter<String>);

    impl Answers {
        fn new(values: &[&str]) -> Answers {
            Answers(
                values
                    .iter()
                    .map(|value| value.to_string())
                    .collect::<Vec<_>>()
                    .into_iter(),
            )
        }

        fn ask(&mut self, _prompt: &str) -> Option<String> {
            self.0.next()
        }
    }

    #[test]
    fn a_whole_file_fence_is_removed_but_inner_fences_stay() {
        let wrapped = "```markdown\n# Soul\nUse `ls`:\n```bash\nls\n```\n```";
        assert_eq!(strip_fences(wrapped), "# Soul\nUse `ls`:\n```bash\nls\n```");
        assert_eq!(strip_fences("  plain text \n"), "plain text");
    }

    #[test]
    fn nothing_is_written_until_the_draft_is_accepted() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        let drafts: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let draft = |description: &str, _model: &str| {
            drafts.borrow_mut().push(description.to_string());
            assert!(
                !dir.join("SOUL.md").exists(),
                "the draft must be shown before anything is written"
            );
            Ok(format!("You are terse. (draft {})", drafts.borrow().len()))
        };
        let mut answers = Answers::new(&["terse", "y"]);
        let path = wizard_with(&dir, "zai/glm", &mut |prompt| answers.ask(prompt), &draft)
            .expect("written");
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "You are terse. (draft 1)\n"
        );
    }

    #[test]
    fn redraft_carries_the_correction_into_the_next_draft() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        let seen: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let draft = |description: &str, _model: &str| {
            seen.borrow_mut().push(description.to_string());
            Ok(format!("draft {}", seen.borrow().len()))
        };
        let mut answers = Answers::new(&["blunt", "r", "less formal", "y"]);
        wizard_with(&dir, "", &mut |prompt| answers.ask(prompt), &draft);
        let seen = seen.into_inner();
        assert_eq!(seen[0], "blunt");
        assert!(seen[1].contains("less formal"), "{:?}", seen[1]);
        assert_eq!(
            std::fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            "draft 2\n"
        );
    }

    #[test]
    fn declining_or_a_failed_draft_leaves_a_template_with_no_persona() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        let mut answers = Answers::new(&["blunt", "n"]);
        wizard_with(&dir, "", &mut |prompt| answers.ask(prompt), &|_, _| {
            Ok("You are blunt.".into())
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            format!("{}\n", TEMPLATE.trim_end())
        );

        let other = sandbox.path().join("other");
        let mut answers = Answers::new(&["blunt"]);
        wizard_with(&other, "", &mut |prompt| answers.ask(prompt), &|_, _| {
            Err("timeout".into())
        });
        assert!(other.join("SOUL.md").is_file());
    }

    #[test]
    fn an_existing_soul_is_kept_unless_replacing_is_confirmed() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SOUL.md"), "mine\n").unwrap();
        let mut answers = Answers::new(&["n"]);
        wizard_with(&dir, "", &mut |prompt| answers.ask(prompt), &|_, _| {
            Ok("new".into())
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            "mine\n"
        );

        let mut answers = Answers::new(&["y", "terse", "y"]);
        wizard_with(&dir, "", &mut |prompt| answers.ask(prompt), &|_, _| {
            Ok("new".into())
        });
        assert_eq!(
            std::fs::read_to_string(dir.join("SOUL.md")).unwrap(),
            "new\n"
        );
    }

    #[test]
    fn no_terminal_skips_the_question_instead_of_crashing() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        wizard_with(&dir, "", &mut |_| None, &|_, _| Ok("unused".into()));
        assert!(dir.join("SOUL.md").is_file());
    }

    #[test]
    fn a_skipped_persona_writes_only_the_template() {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("gw");
        std::fs::create_dir_all(&dir).unwrap();
        let mut answers = Answers::new(&["   "]);
        let path = wizard_with(&dir, "", &mut |prompt| answers.ask(prompt), &|_, _| {
            Ok("never".into())
        });
        assert_eq!(
            std::fs::read_to_string(path.unwrap()).unwrap(),
            format!("{}\n", TEMPLATE.trim_end())
        );
    }

    #[test]
    fn the_prompt_carries_the_description_verbatim() {
        let text = prompt("terse and factual");
        assert!(
            text.contains("The person describes the persona they want as: terse and factual\n")
        );
        assert!(text.ends_with("no preamble."));
    }
}
