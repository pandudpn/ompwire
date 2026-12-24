//! Port of src/ompwire/cli.py: interactive/one-shot chat in the terminal, through the engine.
//!
//! The terminal is just another [`engine::Surface`]: the agent process, its session, approvals,
//! the drain and the pacing live in `ChatAgent`, so this and the chat transports cannot drift
//! apart. What is left here is what a terminal does with a turn: print it.

use std::io::{IsTerminal, Write};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;

use crate::config::Config;
use crate::engine::{self, ChatAgent, FloodWait, PostKind, SentId, Surface, TypingGuard};
use crate::omp_config;
use crate::tg_html::{AdvisorNote, JobCard, PlanItem, ToolTrace};

/// A tool's output here is a hint that it worked, not the report.
pub const OUTPUT_LINES: usize = 3;
pub const HELP: &str = "/new  fresh session · /stop  cancel turn · /model <id> · /mode \
                        <default|plan> · /context  context usage · /compaction [10-95|off|on] · \
                        /exit";

/// ANSI dim, only where a terminal is actually looking at it.
fn dim(text: &str) -> String {
    if std::io::stdout().is_terminal() {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn index_of(labels: &[String], words: &[&str]) -> Option<usize> {
    labels.iter().position(|label| {
        let lower = label.to_lowercase();
        words.iter().any(|word| lower.contains(word))
    })
}

/// A typed number; empty means the first option, anything else is a refusal.
fn picked(choice: &str, labels: &[String]) -> Option<usize> {
    let choice = choice.trim();
    let choice = if choice.is_empty() { "1" } else { choice };
    if let Ok(number) = choice.parse::<usize>()
        && number >= 1
        && number <= labels.len()
    {
        return Some(number - 1);
    }
    index_of(labels, &["deny", "reject"])
}

/// One line from the terminal, with its prompt written first; `None` at end of input.
async fn read_line(prompt: &str) -> Option<String> {
    let prompt = prompt.to_string();
    tokio::task::spawn_blocking(move || {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        }
    })
    .await
    .unwrap_or(None)
}

/// What the terminal shows of a turn: answer text, one line per tool, a file path.
pub struct TerminalSurface {
    show_reasoning: bool,
    /// set by `run_chat` once the agent exists: an approval answer goes to the engine
    agent: Mutex<Option<Arc<ChatAgent>>>,
    offered: Mutex<Vec<String>>,
}

impl TerminalSurface {
    pub fn new(config: &Config) -> TerminalSurface {
        TerminalSurface {
            show_reasoning: config.bool("stream", "show_reasoning", false),
            agent: Mutex::new(None),
            offered: Mutex::new(Vec::new()),
        }
    }

    /// The offer is spent either way.
    pub fn pick_option(&self, line: &str) -> Option<String> {
        let offered = std::mem::take(&mut *self.offered.lock().unwrap_or_else(|p| p.into_inner()));
        let index = line.trim().parse::<usize>().ok()?.checked_sub(1)?;
        offered.get(index).cloned()
    }

    /// What one typed line sends: the option it names, or the line itself.
    ///
    /// The number is only a handle on the choice; the agent must receive the option's text.
    pub fn sent(&self, line: &str) -> String {
        self.pick_option(line).unwrap_or_else(|| line.to_string())
    }

    fn attach(&self, agent: Arc<ChatAgent>) {
        *self.agent.lock().unwrap_or_else(|p| p.into_inner()) = Some(agent);
    }

    fn agent(&self) -> Option<Arc<ChatAgent>> {
        self.agent.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Hand the choice to the engine, which records it and rewrites the prompt.
    async fn answer(&self, token: &str, index: Option<usize>) {
        let (Some(index), Some(agent)) = (index, self.agent()) else {
            return;
        };
        if let Some(label) = agent.answer_permission(token, index).await {
            println!("approval · {label}");
        }
    }
}

#[async_trait]
impl Surface for TerminalSurface {
    fn label(&self) -> &str {
        "cli"
    }

    /// No rate limit here; the cap only stops one runaway trace.
    fn limit(&self) -> usize {
        100_000
    }

    /// No rate limit and no message timestamps: the answer is printed as the agent writes it.
    fn streams(&self) -> bool {
        true
    }

    fn trace(&self, trace: &ToolTrace) -> String {
        let detail = if trace.command.is_empty() {
            &trace.title
        } else {
            &trace.command
        };
        let tool = if trace.tool.is_empty() {
            &trace.kind
        } else {
            &trace.tool
        };
        let mut head = format!("[tool] {tool}");
        if !detail.is_empty() {
            head.push_str(&format!(" · {detail}"));
        }
        if !trace.status.is_empty() {
            head.push_str(&format!(" · {}", trace.status));
        }
        let output: Vec<&str> = trace.output.trim().lines().collect();
        if !output.is_empty() {
            for line in output.iter().take(OUTPUT_LINES) {
                head.push_str(&format!("\n    {line}"));
            }
            if output.len() > OUTPUT_LINES {
                head.push_str(&format!("\n    … +{} line(s)", output.len() - OUTPUT_LINES));
            }
        }
        head
    }

    fn reasoning(&self, text: &str) -> String {
        dim(&format!("… reasoning\n{text}"))
    }

    fn advisor(&self, notes: &[AdvisorNote]) -> String {
        let mut lines = vec!["[advisor]".to_string()];
        lines.extend(
            notes
                .iter()
                .map(|note| format!("  {}: {}", note.severity, note.note)),
        );
        lines.join("\n")
    }

    fn plan(&self, items: &[PlanItem]) -> String {
        let done = items
            .iter()
            .filter(|item| item.status == "completed")
            .count();
        let mut lines = vec![format!("[todo] {done}/{} done", items.len())];
        lines.extend(items.iter().map(|item| {
            let mark = match item.status.as_str() {
                "completed" => "[x]",
                "in_progress" => "[>]",
                _ => "[ ]",
            };
            format!("  {mark} {}", item.content)
        }));
        lines.join("\n")
    }

    fn dropped(&self, count: i64) -> String {
        format!("… {count} tool call(s) not shown")
    }

    fn join(&self, blocks: &[String]) -> String {
        blocks.join("\n")
    }

    fn job(&self, card: &JobCard) -> String {
        let mut lines = vec![format!("[job] {} · {}", card.name, engine::job_line(card))];
        lines.extend(
            engine::job_details(card)
                .into_iter()
                .map(|(label, value)| format!("  {}: {value}", label.to_lowercase())),
        );
        lines.join("\n")
    }

    fn jobs(&self, group: &[JobCard], spawned: i64) -> String {
        let word = if spawned == 1 { "agent" } else { "agents" };
        let background = if group.iter().any(|card| card.detached) {
            "background "
        } else {
            ""
        };
        let mut lines = vec![format!("[jobs] {spawned} {background}{word} spawned")];
        for card in group {
            lines.push(format!("  {}", engine::job_row(card)));
            if !card.task.is_empty() {
                lines.push(format!("    {}", card.task));
            }
        }
        let totals = engine::group_totals(group);
        if !totals.is_empty() {
            lines.push(format!("  {totals}"));
        }
        lines.join("\n")
    }

    async fn post(&self, body: &str, kind: PostKind) -> Result<Option<SentId>, FloodWait> {
        if body.is_empty() {
            return Ok(None);
        }
        if kind == PostKind::Reasoning && !self.show_reasoning {
            return Ok(None);
        }
        // the answer arrives as markdown and is printed as written: the terminal is the renderer
        println!("{body}");
        let _ = std::io::stdout().flush();
        // None means "not delivered" to the engine; a printed line was delivered
        Ok(Some(SentId::key("cli")))
    }

    async fn stream(&self, delta: &str) -> anyhow::Result<()> {
        print!("{delta}");
        let _ = std::io::stdout().flush();
        Ok(())
    }

    async fn end_stream(&self) -> anyhow::Result<()> {
        println!();
        let _ = std::io::stdout().flush();
        Ok(())
    }

    async fn typing(&self) -> TypingGuard {
        TypingGuard::none()
    }

    /// Number the answers and remember them.
    ///
    /// An `ask` question blocks the turn on the agent side, so the terminal answers it right
    /// here: the REPL is inside `ask` and cannot read a line while the turn runs. The
    /// `<<options:>>` marker card is not an ask; its answer is the next line the REPL reads.
    async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
        *self.offered.lock().unwrap_or_else(|p| p.into_inner()) = options.to_vec();
        if !question.is_empty() {
            println!("{question}");
        }
        for (index, option) in options.iter().enumerate() {
            println!("{}. {option}", index + 1);
        }
        let Some(agent) = self.agent() else {
            println!("answer with a number, or type your own reply");
            return Ok(());
        };
        if agent.pending_ask().is_none() {
            println!("answer with a number, or type your own reply");
            return Ok(());
        }
        println!("answer with a number, type your own reply, or 0 to skip");
        match read_line("> ").await {
            None => {
                agent.answer_ask(None, None, true).await?;
            }
            Some(line) => {
                let lower = line.to_lowercase();
                if lower == "0" || lower == "skip" {
                    agent.answer_ask(None, None, true).await?;
                } else if let Ok(number) = line.parse::<usize>()
                    && number >= 1
                    && number <= options.len()
                {
                    agent.answer_ask(None, Some(number - 1), false).await?;
                } else if !line.is_empty() {
                    agent.answer_ask(Some(&line), None, false).await?;
                } else {
                    agent.answer_ask(None, None, true).await?;
                }
            }
        }
        Ok(())
    }

    async fn ask_permission(
        &self,
        token: &str,
        kind: &str,
        detail: &str,
        labels: &[String],
    ) -> anyhow::Result<Option<SentId>> {
        if !std::io::stdin().is_terminal() {
            // one-shot runs cannot answer a prompt; approve rather than hang
            let allow = index_of(labels, &["allow"]);
            let refuse = index_of(labels, &["deny", "reject"]);
            self.answer(token, allow.or(refuse)).await;
            return Ok(None);
        }
        let mut lines = vec![format!("\napproval needed · {kind}")];
        if !detail.is_empty() {
            lines.push(detail.to_string());
        }
        lines.extend(
            labels
                .iter()
                .enumerate()
                .map(|(index, label)| format!("  {}. {label}", index + 1)),
        );
        let prompt = format!("{}\nchoose [1]: ", lines.join("\n"));
        let Some(choice) = read_line(&prompt).await else {
            // nobody is there to decide: refuse, the way a closed stdin always did
            self.answer(token, index_of(labels, &["deny", "reject"]))
                .await;
            return Ok(None);
        };
        self.answer(token, picked(&choice, labels)).await;
        Ok(None)
    }

    async fn settle_permission(
        &self,
        _handle: Option<&SentId>,
        kind: &str,
        _detail: &str,
        outcome: &str,
        expired: bool,
    ) -> anyhow::Result<()> {
        if expired {
            println!("approval expired · {kind}");
        } else {
            println!("approval · {outcome}");
        }
        Ok(())
    }

    async fn send_file(&self, path: &std::path::Path, _as_photo: bool) -> anyhow::Result<()> {
        println!("[file] {}", path.display());
        Ok(())
    }

    async fn offer_schedule(
        &self,
        name: &str,
        expression: &str,
        gateway: &str,
        _prompt: &str,
    ) -> anyhow::Result<()> {
        println!(
            "schedule proposed · {name} · {expression} → {gateway}\n\
             a schedule is created from a chat transport; nothing is scheduled from here"
        );
        Ok(())
    }

    async fn notice(&self, text: &str) -> anyhow::Result<Option<SentId>> {
        println!("{text}");
        Ok(None)
    }
}

async fn repl(agent: &Arc<ChatAgent>, surface: &Arc<TerminalSurface>) -> i32 {
    loop {
        let Some(line) = read_line("\n> ").await else {
            println!();
            return 0;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if line == "/exit" || line == "/quit" {
            return 0;
        }
        if line == "/new" {
            match agent.new_session().await {
                Ok(crate::engine::NewSession::Started(session_id)) => {
                    let short: String = session_id.chars().take(8).collect();
                    println!("new session {short}");
                }
                Ok(crate::engine::NewSession::Pending) => {
                    println!("a turn is still running; the new session starts when it ends")
                }
                Err(exc) => eprintln!("error: {exc}"),
            }
            continue;
        }
        if line == "/stop" {
            let cancelled = agent.cancel().await.unwrap_or(false);
            println!(
                "{}",
                if cancelled {
                    "cancel sent"
                } else {
                    "nothing running"
                }
            );
            continue;
        }
        if line == "/help" {
            println!("{HELP}");
            continue;
        }
        if line == "/context" {
            let used = agent.context();
            println!("{}", engine::context_line(used.used, used.size));
            continue;
        }
        if line == "/compaction" {
            let arg = line["/compaction".len()..]
                .trim()
                .to_lowercase()
                .trim_end_matches('%')
                .to_string();
            let context = agent.context();
            if arg.is_empty() {
                let current = omp_config::read_compaction();
                let state = if current.get("enabled") == Some(&json!(false)) {
                    "off"
                } else {
                    "on"
                };
                let threshold = current
                    .get("thresholdPercent")
                    .map(crate::config::value_text)
                    .unwrap_or_else(|| "?".to_string());
                println!(
                    "{state} at {threshold}% · context {}",
                    engine::context_line(context.used, context.size)
                );
            } else if arg == "off" || arg == "on" {
                match omp_config::set_compaction(omp_config::CompactionChanges::enabled(
                    arg == "on",
                )) {
                    Ok(_) => println!("compaction {arg}"),
                    Err(exc) => eprintln!("error: {exc}"),
                }
            } else {
                match arg.parse::<i64>() {
                    Ok(percent) => match omp_config::set_compaction(
                        omp_config::CompactionChanges::threshold(percent),
                    ) {
                        Ok(new) => println!(
                            "compaction at {}%",
                            new.get("thresholdPercent")
                                .map(crate::config::value_text)
                                .unwrap_or_default()
                        ),
                        Err(exc) => eprintln!("error: {exc}"),
                    },
                    Err(exc) => eprintln!("error: {exc}"),
                }
            }
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("/model ")
            .or_else(|| line.strip_prefix("/mode "))
        {
            let (config_id, value) = rest.split_once(' ').unwrap_or((rest, ""));
            let config_id = config_id.trim();
            let value = value.trim();
            if let Err(exc) = agent.ensure().await {
                eprintln!("error: {exc}");
                continue;
            }
            if let Err(exc) = agent.set_option(config_id, value).await {
                eprintln!("error: {exc}");
            }
            continue;
        }
        if agent.pending_ask().is_some() {
            // an ask question is open: a number picks its option, "skip" cancels, anything
            // else is free text
            let lower = line.to_lowercase();
            if lower == "skip" || lower == "0" {
                let _ = agent.answer_ask(None, None, true).await;
            } else if let Ok(number) = line.parse::<usize>()
                && number >= 1
                && number <= agent.pending_options().len()
            {
                let _ = agent.answer_ask(None, Some(number - 1), false).await;
            } else {
                let _ = agent.answer_ask(Some(&line), None, false).await;
            }
            continue;
        }
        let text = surface.sent(&line);
        if let Err(exc) = agent.ask(&text, &[], 0, None).await {
            eprintln!("error: {exc}");
        }
    }
}

async fn chat(agent: &Arc<ChatAgent>, surface: &Arc<TerminalSurface>, query: Option<&str>) -> i32 {
    if let Some(query) = query {
        return match agent.ask(query, &[], 0, None).await {
            Ok(_) => 0,
            Err(exc) => {
                eprintln!("error: {exc}");
                1
            }
        };
    }
    repl(agent, surface).await
}

/// `ompwire chat`: the same engine the transports drive, with a terminal for a surface.
pub fn run_chat(config: Config, key: &str, query: Option<&str>, cwd: Option<&str>) -> i32 {
    let mut config = config;
    // Telegram's one-message-a-second pacing has nothing to protect in a terminal
    config.set("stream", "min_gap", json!(0.0));
    let surface = Arc::new(TerminalSurface::new(&config));
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(exc) => {
            eprintln!("error: {exc}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let agent = match ChatAgent::new(config, key, surface.clone()) {
            Ok(agent) => agent,
            Err(exc) => {
                eprintln!("error: {exc}");
                return 1;
            }
        };
        surface.attach(agent.clone());
        if let Some(cwd) = cwd {
            agent.set_cwd(cwd);
        }
        // the terminal does not resume a cut turn: a row left by a crashed CLI is dropped here,
        // and Telegram's resume only ever looks at its own prefix
        let _ = agent.store().end_turn(key);
        let code = match agent.ensure().await {
            Ok(()) => {
                let info = agent.info();
                let name = info
                    .get("agentInfo")
                    .and_then(|inner| inner.get("name"))
                    .map(crate::config::value_text)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "omp".to_string());
                let version = agent.agent_version();
                let version = if version.is_empty() { "?" } else { &version };
                let session_id = agent.session_id();
                let short: String = session_id.chars().take(8).collect();
                println!(
                    "ompwire · {name} {version} · session {short} · cwd {}",
                    agent.cwd()
                );
                chat(&agent, &surface, query).await
            }
            Err(exc) => {
                eprintln!("error: {exc}");
                1
            }
        };
        let _ = agent.shutdown().await;
        code
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> Vec<String> {
        vec!["allow once".into(), "allow always".into(), "deny".into()]
    }

    #[test]
    fn an_empty_answer_is_the_first_option() {
        assert_eq!(picked("", &labels()), Some(0));
    }

    #[test]
    fn a_typed_number_is_that_option_and_out_of_range_is_a_refusal() {
        assert_eq!(picked("2", &labels()), Some(1));
        assert_eq!(picked("9", &labels()), Some(2), "out of range means deny");
    }

    #[test]
    fn anything_that_is_not_a_number_is_a_refusal() {
        assert_eq!(picked("nope", &labels()), Some(2));
    }

    #[test]
    fn a_numbered_line_stands_for_the_option_it_names_once() {
        let surface = TerminalSurface::new(&Config::default());
        *surface.offered.lock().unwrap() = vec!["postgres".into(), "mysql".into()];
        assert_eq!(surface.pick_option("2").as_deref(), Some("mysql"));
        assert_eq!(surface.pick_option("2"), None, "the offer is spent");
    }

    #[test]
    fn a_tool_line_is_one_line_and_three_lines_of_output() {
        let surface = TerminalSurface::new(&Config::default());
        let trace = ToolTrace {
            kind: "execute".into(),
            tool: "execute".into(),
            title: "ls -la".into(),
            command: "ls -la".into(),
            status: "completed".into(),
            output: "a\nb\nc\nd\n".into(),
            ..Default::default()
        };
        let rendered = surface.trace(&trace);
        assert!(rendered.starts_with("[tool] execute · ls -la · completed"));
        assert!(rendered.contains("\n    a\n    b\n    c"));
        assert!(!rendered.contains("    d"));
        assert!(rendered.ends_with("+1 line(s)"));
    }

    #[test]
    fn a_todo_list_counts_what_is_done() {
        let surface = TerminalSurface::new(&Config::default());
        let items = vec![
            PlanItem {
                content: "read".into(),
                status: "completed".into(),
            },
            PlanItem {
                content: "write".into(),
                status: "in_progress".into(),
            },
            PlanItem {
                content: "test".into(),
                status: "pending".into(),
            },
        ];
        assert_eq!(
            surface.plan(&items),
            "[todo] 1/3 done\n  [x] read\n  [>] write\n  [ ] test"
        );
    }

    #[test]
    fn one_spawned_agent_is_singular_and_a_detached_group_says_background() {
        let surface = TerminalSurface::new(&Config::default());
        let mut card = JobCard {
            name: "sonic".into(),
            agent: "task".into(),
            status: "running".into(),
            task: "read the note".into(),
            detached: true,
            ..Default::default()
        };
        let rendered = surface.jobs(std::slice::from_ref(&card), 1);
        assert!(rendered.starts_with("[jobs] 1 background agent spawned"));
        assert!(rendered.contains("    read the note"));
        card.detached = false;
        assert!(
            surface
                .jobs(std::slice::from_ref(&card), 2)
                .starts_with("[jobs] 2 agents spawned")
        );
    }

    #[test]
    fn an_advisor_note_is_named_with_its_severity() {
        let surface = TerminalSurface::new(&Config::default());
        let notes = vec![AdvisorNote {
            severity: "warn".into(),
            note: "the build is stale".into(),
        }];
        assert_eq!(
            surface.advisor(&notes),
            "[advisor]\n  warn: the build is stale"
        );
    }

    #[test]
    fn the_terminal_never_drops_a_line_and_takes_the_answer_as_written() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let surface = TerminalSurface::new(&Config::default());
        assert!(surface.streams());
        assert_eq!(surface.limit(), 100_000);
        let sent = runtime.block_on(surface.post("hi", PostKind::Text));
        assert!(sent.expect("no flood").is_some());
        assert!(
            runtime
                .block_on(surface.post("thinking", PostKind::Reasoning))
                .expect("no flood")
                .is_none(),
            "reasoning stays off until /reasoning turns it on"
        );
    }

    #[test]
    fn a_numbered_answer_is_sent_as_the_option_text() {
        // The number is a handle: what the agent receives is the option's own words.
        let surface = TerminalSurface::new(&Config::default());
        *surface.offered.lock().unwrap() = vec!["postgres".into(), "mysql".into()];
        assert_eq!(surface.sent("2"), "mysql");
        assert_eq!(surface.sent("halo"), "halo");
        // the offer is spent, so a later number is just text
        assert_eq!(surface.sent("2"), "2");
    }

    #[test]
    fn the_terminal_prints_a_card_per_update() {
        // Each update is a new printed card, never an edit: a terminal cannot edit what it wrote.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let surface = TerminalSurface::new(&Config::default());
        let card = JobCard {
            name: "CountPy".into(),
            agent: "task".into(),
            model: "omniroute/coding-worker:xhigh".into(),
            status: "running".into(),
            last_intent: "Counting py files".into(),
            last_tool: "bash: find . -name '*.py'".into(),
            tool_count: 3,
            duration_ms: 80_000,
            ..JobCard::default()
        };
        let body = surface.job(&card);
        assert!(
            body.starts_with("[job] CountPy · running · 1m20s · 3 tools"),
            "{body}"
        );
        assert!(
            body.contains("  model: omniroute/coding-worker:xhigh"),
            "{body}"
        );
        assert!(
            body.contains("  last action: Counting py files · bash: find . -name '*.py'"),
            "{body}"
        );
        for _ in 0..2 {
            let sent = runtime.block_on(surface.job_card("job:1", &body));
            assert!(
                sent.expect("printed").is_some(),
                "each update is its own message"
            );
        }
    }

    #[test]
    fn the_terminal_renders_the_summary() {
        let surface = TerminalSurface::new(&Config::default());
        let mut running = JobCard {
            name: "CountPy".into(),
            agent: "task".into(),
            status: "running".into(),
            tool_count: 3,
            duration_ms: 80_000,
            detached: true,
            ..JobCard::default()
        };
        let done = JobCard {
            name: "DateNow".into(),
            agent: "task".into(),
            status: "completed".into(),
            tool_count: 3,
            duration_ms: 80_000,
            detached: true,
            ..JobCard::default()
        };
        let body = surface.jobs(&[running.clone(), done], 2);
        assert_eq!(
            body.lines().collect::<Vec<_>>(),
            [
                "[jobs] 2 background agents spawned",
                "  CountPy · task · running · 1m20s · 3 tools",
                "  DateNow · task · ✅ done · 3 tools",
                "  1 running · 1 done · 6 tools",
            ]
        );
        running.detached = false;
        assert!(
            surface
                .jobs(&[running], 2)
                .starts_with("[jobs] 2 agents spawned")
        );
    }
}
