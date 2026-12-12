//! Port of src/ompwire/schedule_run.py: one scheduled run, start to finish, in a process that
//! exits when the run does.
//!
//! This is what the timer's `oneshot` unit calls. A prompt schedule builds the agent, runs exactly
//! one prompt, sends the result to the gateway the schedule names, records what happened, and
//! returns. A command schedule runs one shell command instead, with no agent and no model, and
//! sends what it printed. There is no loop and no daemon: when this function returns, nothing of
//! ompwire is still running.
//!
//! Sending goes through the target gateway kind's `Delivery`, which talks to the platform directly
//! with that gateway's credential, so a result still arrives when its poller is stopped. Only the
//! credential has to be valid.
//!
//! Nobody is watching, so the defaults are the cautious ones: no session is persisted, a tool that
//! would need approval is denied rather than waited on, and the turn is bounded by the schedule's
//! timeout. `--yolo` per schedule opts out of the approval refusal, deliberately and visibly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::attachments::{self, Outgoing};
use crate::config::Config;
use crate::delivery::{self, Report};
use crate::engine::{self, ChatAgent, FloodWait, PostKind, SentId, Surface, TypingGuard};
use crate::format;
use crate::gateways::{self, GatewayError};
use crate::logs;
use crate::paths;
use crate::schedules;
use crate::tg_html::{AdvisorNote, JobCard, PlanItem, ToolTrace};

/// A command run's output stays on disk this long, for when a report is not enough.
pub const COMMAND_KEEP_DAYS: i64 = 30;
/// Newest files one command's folder keeps. Age alone is not a bound: a two-minute timer writes
/// 720 files a day, which is 21 600 files before the first one is old enough to go.
pub const COMMAND_KEEP_FILES: usize = 500;
/// Characters of output a failure report quotes.
pub const COMMAND_TAIL: usize = 3000;

/// What the run cost and what it touched, in the order a person reads it.
pub fn meta(item: &schedules::Schedule, run: &RunMeta) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    if !run.model.is_empty() {
        rows.push(("model".to_string(), run.model.clone()));
    }
    if !run.thinking.is_empty() {
        rows.push(("thinking".to_string(), run.thinking.clone()));
    }
    rows.push(("took".to_string(), format!("{:.1}s", run.duration)));
    if run.tools > 0 {
        let mut detail = format!(
            "{} tool{}",
            run.tools,
            if run.tools == 1 { "" } else { "s" }
        );
        if !run.subagents.is_empty() {
            detail.push_str(&format!(" · subagent {}", run.subagents));
        }
        rows.push(("used".to_string(), detail));
    }
    let input = run
        .usage
        .get("inputTokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let output = run
        .usage
        .get("outputTokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if input != 0 || output != 0 {
        rows.push((
            "token".to_string(),
            format!(
                "{} in · {} out",
                format::tokens(Some(input)),
                format::tokens(Some(output))
            ),
        ));
    }
    if !item.command.is_empty() {
        rows.push((
            "sent to".to_string(),
            format!("{} · command, no agent", item.gateway),
        ));
    } else {
        rows.push((
            "sent to".to_string(),
            format!(
                "{} · {}",
                item.gateway,
                if item.ephemeral {
                    "ephemeral"
                } else {
                    "session"
                }
            ),
        ));
    }
    rows
}

/// What one run cost and what it touched; the fields a card shows and nothing else.
#[derive(Clone, Debug, Default)]
pub struct RunMeta {
    pub ok: bool,
    pub word: String,
    pub error: String,
    pub duration: f64,
    pub model: String,
    pub thinking: String,
    pub tools: i64,
    pub subagents: String,
    pub usage: serde_json::Map<String, serde_json::Value>,
}

impl RunMeta {
    fn ok() -> RunMeta {
        RunMeta {
            ok: true,
            ..RunMeta::default()
        }
    }
}

/// Where the report goes: the gateway's first allowed user, as the transport spells it.
fn target(item: &schedules::Schedule) -> anyhow::Result<String> {
    let gateway = gateways::get(&item.gateway)?;
    if gateway.allowed.is_empty() {
        anyhow::bail!(
            "gateway '{}' has no allowed users, so there is nowhere to send the result",
            item.gateway
        );
    }
    Ok(gateway
        .home
        .clone()
        .unwrap_or_else(|| gateway.allowed[0].clone()))
}

/// The delivery for one gateway kind, with every transport's factory installed first.
fn delivery_for(
    kind_gateway: &gateways::Gateway,
) -> Result<Box<dyn delivery::Delivery>, GatewayError> {
    crate::tg_surface::register_delivery();
    crate::wa_outbox::register_delivery();
    delivery::for_gateway(kind_gateway)
}

async fn deliver(
    item: &schedules::Schedule,
    text: &str,
    files: Vec<Outgoing>,
    rejected: Vec<String>,
    run: Option<&RunMeta>,
) -> anyhow::Result<usize> {
    let empty = RunMeta::ok();
    let run = run.unwrap_or(&empty);
    let gateway = gateways::get(&item.gateway)?;
    let body = text.trim();
    let report = Report {
        title: item.name.clone(),
        when: format!("{} · {}", schedules::describe(item), item.timezone),
        ok: run.ok,
        word: if run.ok {
            "done".to_string()
        } else if run.word.is_empty() {
            "failed".to_string()
        } else {
            run.word.clone()
        },
        rows: meta(item, run),
        body_markdown: if body.is_empty() {
            "(the agent returned no text)".to_string()
        } else {
            body.to_string()
        },
        error: run.error.clone(),
        footer: format!(
            "{} · {:.1}s · {}",
            format::now_wib(),
            run.duration,
            item.name
        ),
        files,
        rejected,
    };
    delivery_for(&gateway)?
        .deliver(&target(item)?, &report)
        .await
}

/// A run that fails at 04:00 must say so in the chat, not only in the journal.
///
/// Awaited inside the run's own runtime. Every caller is already inside `run_turn`'s `block_on`,
/// and driving a second runtime from there panics with "Cannot start a runtime from within a
/// runtime" - which loses exactly the report this exists to send.
async fn report_failure(item: &schedules::Schedule, run: &RunMeta) {
    if let Err(exc) = deliver(item, "", Vec::new(), Vec::new(), Some(run)).await {
        // the chat may be unreachable; the journal still has the reason
        tracing::error!(
            "schedule {}: could not report the failure: {exc}",
            item.name
        );
    }
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
}

/// Resolves when the unit is stopped: the handler only sets a flag, so nothing dies mid-turn.
async fn stopped() {
    loop {
        if interrupted() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A persisted schedule picks its session up next time out; an ephemeral one leaves nothing.
fn clear_if_ephemeral(agent: &ChatAgent, key: &str, ephemeral: bool) {
    if ephemeral {
        let _ = agent.store().clear(key);
    }
}

/// What one unattended turn did.
enum Turn {
    Done(String),
    /// the schedule's timeout, or systemd's stop, ended the turn
    Stopped,
    Failed(anyhow::Error),
}

/// A surface that renders nothing: the answer comes back from `ask`, the card is built here.
struct HeadlessSurface {
    subagents: Mutex<Vec<String>>,
}

impl HeadlessSurface {
    fn new() -> HeadlessSurface {
        HeadlessSurface {
            subagents: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl Surface for HeadlessSurface {
    fn label(&self) -> &str {
        "schedule"
    }

    fn limit(&self) -> usize {
        1_000_000
    }

    async fn post(&self, _body: &str, _kind: PostKind) -> Result<Option<SentId>, FloodWait> {
        // nothing is sent here: the scheduled run has exactly one message, the card
        Ok(Some(SentId::key("schedule")))
    }

    fn trace(&self, _trace: &ToolTrace) -> String {
        String::new()
    }

    fn reasoning(&self, _text: &str) -> String {
        String::new()
    }

    fn advisor(&self, _notes: &[AdvisorNote]) -> String {
        String::new()
    }

    fn plan(&self, _items: &[PlanItem]) -> String {
        String::new()
    }

    fn dropped(&self, _count: i64) -> String {
        String::new()
    }

    fn join(&self, _blocks: &[String]) -> String {
        String::new()
    }

    async fn typing(&self) -> TypingGuard {
        TypingGuard::none()
    }

    async fn offer_options(&self, _options: &[String], _question: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn ask_permission(
        &self,
        _token: &str,
        _kind: &str,
        _detail: &str,
        _labels: &[String],
    ) -> anyhow::Result<Option<SentId>> {
        // the engine has already cancelled it: nobody is awake to press a button
        Ok(None)
    }

    async fn settle_permission(
        &self,
        _handle: Option<&SentId>,
        _kind: &str,
        _detail: &str,
        _outcome: &str,
        _expired: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn send_file(&self, _path: &Path, _as_photo: bool) -> anyhow::Result<()> {
        Ok(())
    }

    async fn offer_schedule(
        &self,
        _name: &str,
        _expression: &str,
        _gateway: &str,
        _prompt: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn notice(&self, _text: &str) -> anyhow::Result<Option<SentId>> {
        Ok(None)
    }

    fn job(&self, _card: &JobCard) -> String {
        String::new()
    }

    fn jobs(&self, group: &[JobCard], _spawned: i64) -> String {
        let mut names = self.subagents.lock().unwrap_or_else(|p| p.into_inner());
        for card in group {
            let agent = if card.agent.is_empty() {
                "task".to_string()
            } else {
                card.agent.clone()
            };
            let name = if card.name.is_empty() {
                "?".to_string()
            } else {
                card.name.clone()
            };
            names.push(format!("{name} ({agent})"));
        }
        String::new()
    }
}

fn config_max_mb(config: &Config) -> f64 {
    config.f64("files", "max_mb", attachments::DEFAULT_MAX_MB)
}

fn run_turn(item: &schedules::Schedule) -> i32 {
    let target = match target(item) {
        Ok(target) => target,
        Err(exc) => {
            tracing::error!("schedule {}: {exc}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
            return 2;
        }
    };
    // a schedule runs with the settings of the gateway it reports to (its model, its cwd)
    let gateway = match gateways::get(&item.gateway) {
        Ok(gateway) => gateway,
        Err(exc) => {
            tracing::error!("schedule {}: {exc}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
            return 2;
        }
    };
    let config = match gateways::config_for(&gateway, None) {
        Ok(config) => config,
        Err(exc) => {
            tracing::error!("schedule {}: {exc}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
            return 2;
        }
    };
    tracing::info!(
        "schedule {}: start (gateway={} target={target} approval={})",
        item.name,
        item.gateway,
        item.approval
    );

    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(exc) => {
            tracing::error!("schedule {}: {exc}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
            return 1;
        }
    };
    let name = item.name.clone();
    let item = item.clone();
    runtime.block_on(async move {
        let surface = Arc::new(HeadlessSurface::new());
        let key = if item.ephemeral {
            format!("schedule:{}:{}", item.name, uuid::Uuid::new_v4())
        } else {
            format!("schedule:{}", item.name)
        };
        let cwd = match config.str("agent", "cwd", "") {
            empty if empty.is_empty() => paths::home(),
            cwd => paths::expand(cwd),
        };
        let started = Instant::now();
        let agent = match ChatAgent::new(config.clone(), key.clone(), surface.clone()) {
            Ok(agent) => agent,
            Err(exc) => {
                let mut run = RunMeta::ok();
                run.ok = false;
                run.word = "failed".to_string();
                run.error = exc.to_string();
                run.duration = started.elapsed().as_secs_f64();
                tracing::error!("schedule {}: failed: {exc}", item.name);
                let _ = schedules::mark(&name, &format!("failed: {}", clip(&exc.to_string())));
                report_failure(&item, &run).await;
                return 1;
            }
        };
        agent.set_cwd(cwd.display().to_string());
        // an ephemeral run must not resume the last one
        let _ = agent.store().end_turn(&key);

        let mut run = RunMeta::ok();
        // the schedule's timeout is the whole turn, and a turn that ran out is reported as
        // "stopped", not as a failure: systemd sends the same SIGTERM at the same wall clock
        let turn = async {
            let step = async {
                agent.ensure().await?;
                let wanted_model = config.str("agent", "model", "");
                if !wanted_model.is_empty() {
                    agent.set_option("model", &wanted_model).await?;
                }
                let wanted_thinking = config.str("agent", "thinking", "");
                if !wanted_thinking.is_empty() {
                    agent.set_option("thinking", &wanted_thinking).await?;
                }
                agent.ask(&item.prompt, &[], 0, None).await
            };
            let timeout = Duration::from_secs_f64(item.timeout.max(0.0));
            let timed = async {
                match tokio::time::timeout(timeout, step).await {
                    Err(_) => Turn::Stopped,
                    Ok(Err(exc)) => Turn::Failed(exc),
                    Ok(Ok(text)) => Turn::Done(text),
                }
            };
            // the unit's own TimeoutStartSec sends the same SIGTERM at the same wall clock
            tokio::select! {
                outcome = timed => outcome,
                _ = stopped() => Turn::Stopped,
            }
        };
        let outcome = turn.await;
        run.duration = started.elapsed().as_secs_f64();
        match outcome {
            Turn::Done(text) => {
                run.model = agent.model_label();
                run.thinking = agent.thinking();
                run.tools = agent.tools_used();
                run.subagents = {
                    let names = surface.subagents.lock().unwrap_or_else(|p| p.into_inner());
                    let joined = names.join(", ");
                    joined.chars().take(120).collect()
                };
                if let serde_json::Value::Object(usage) = agent.usage() {
                    run.usage = usage;
                }
                let working_dir = agent.cwd();
                let (clean, files, rejected) =
                    attachments::extract(&text, &working_dir, config_max_mb(&config));
                let sent = match deliver(&item, &clean, files, rejected, Some(&run)).await {
                    Ok(sent) => sent,
                    Err(exc) => {
                        // the turn happened; only the report did not go out
                        run.ok = false;
                        run.word = "failed".to_string();
                        run.error = exc.to_string();
                        run.duration = started.elapsed().as_secs_f64();
                        tracing::error!("schedule {}: failed: {exc}", item.name);
                        let _ =
                            schedules::mark(&name, &format!("failed: {}", clip(&exc.to_string())));
                        report_failure(&item, &run).await;
                        clear_if_ephemeral(&agent, &key, item.ephemeral);
                        return 1;
                    }
                };
                let stop = agent.last_stop_reason();
                let status = format!(
                    "ok {} · {sent} message(s)",
                    if stop.is_empty() { "end_turn" } else { &stop }
                );
                let _ = schedules::mark(&name, &status);
                tracing::info!("schedule {}: {status}", item.name);
                clear_if_ephemeral(&agent, &key, item.ephemeral);
                0
            }
            Turn::Stopped => {
                run.ok = false;
                run.word = "stopped".to_string();
                run.error = "timeout, or systemd stopped the unit".to_string();
                tracing::warn!("schedule {}: stopped mid-turn", item.name);
                let _ = schedules::mark(&name, "stopped: timeout or systemd stop");
                report_failure(&item, &run).await;
                clear_if_ephemeral(&agent, &key, item.ephemeral);
                3
            }
            Turn::Failed(exc) => {
                run.ok = false;
                run.word = "agent failed".to_string();
                run.error = exc.to_string();
                tracing::error!("schedule {}: agent failed: {exc}", item.name);
                let _ =
                    schedules::mark(&name, &format!("failed: agent: {}", clip(&exc.to_string())));
                report_failure(&item, &run).await;
                clear_if_ephemeral(&agent, &key, item.ephemeral);
                1
            }
        }
    })
}

fn clip(text: &str) -> String {
    text.chars().take(120).collect()
}

/// One shell command, no agent and no model.
///
/// Silence is the healthy case. A watcher prints nothing when nothing changed, so a run that
/// printed nothing and exited 0 sends nothing and keeps no file; a run that printed sends what it
/// printed; a run that failed sends its exit code and the tail of its output. What a run did keep
/// stays for [`COMMAND_KEEP_DAYS`] days, and the folder holds at most [`COMMAND_KEEP_FILES`].
/// The command gets the environment without any bot token, as the agent does.
///
/// The command runs first and the gateway is only needed to send the report: a cleanup or a
/// watchdog does its work even when its gateway is renamed, removed or unreachable, and only the
/// report fails, with the output still on disk.
fn run_command(item: &schedules::Schedule) -> i32 {
    let folder = command_log_dir(&item.name);
    if let Err(exc) = std::fs::create_dir_all(&folder) {
        tracing::error!("schedule {}: {exc}", item.name);
        let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
        return 1;
    }
    let stamp = chrono::Utc::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let out_path = folder.join(format!("{stamp}.txt"));
    tracing::info!(
        "schedule {}: start command (gateway={})",
        item.name,
        item.gateway
    );
    let started = Instant::now();
    let code = run_shell(&item.command, &out_path, item.timeout);
    let duration = started.elapsed().as_secs_f64();
    let output = std::fs::read_to_string(&out_path).unwrap_or_default();
    // a watcher that found nothing prints nothing, and that is the healthy case: keeping a file for
    // it would be 720 empty files a day for a two-minute timer, 21 600 of them over 30 days
    if code == Some(0) && output.trim().is_empty() {
        let _ = std::fs::remove_file(&out_path);
    }
    prune(&folder);
    let mut run = RunMeta {
        duration,
        ..RunMeta::ok()
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(exc) => {
            tracing::error!("schedule {}: {exc}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {exc}"));
            return 1;
        }
    };
    match code {
        Some(0) if output.trim().is_empty() => {
            let _ = schedules::mark(&item.name, "ok · nothing to report");
            tracing::info!("schedule {}: ok, no output", item.name);
            0
        }
        Some(0) => {
            let body = format!("```\n{}\n```", output.trim_end());
            match runtime.block_on(deliver(item, &body, Vec::new(), Vec::new(), Some(&run))) {
                Ok(sent) => {
                    let _ = schedules::mark(&item.name, &format!("ok · {sent} message(s)"));
                    tracing::info!("schedule {}: ok, {sent} message(s)", item.name);
                    0
                }
                Err(exc) => {
                    // the command ran; only its report did not go out. The output file keeps what
                    // it printed and the journal says why it was not sent.
                    tracing::error!(
                        "schedule {}: ran, but could not send the report: {exc}",
                        item.name
                    );
                    let _ = schedules::mark(
                        &item.name,
                        &format!("ok · report not sent: {}", clip(&exc.to_string())),
                    );
                    75
                }
            }
        }
        code => {
            let reason = match code {
                None => "timed out".to_string(),
                Some(code) => format!("exit {code}"),
            };
            // the tail, not the head: a script fails after it has printed
            let tail: String = output
                .chars()
                .rev()
                .take(COMMAND_TAIL)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            run.ok = false;
            run.word = "failed".to_string();
            run.error = format!("{reason}\n{tail}").trim().to_string();
            tracing::error!("schedule {}: command {reason}", item.name);
            let _ = schedules::mark(&item.name, &format!("failed: {reason}"));
            if let Err(exc) =
                runtime.block_on(deliver(item, "", Vec::new(), Vec::new(), Some(&run)))
            {
                tracing::error!(
                    "schedule {}: could not report the failure: {exc}",
                    item.name
                );
            }
            code.unwrap_or(1)
        }
    }
}

/// Run the command in its own process group and wait for it, killing the group on a timeout.
fn run_shell(command: &str, out_path: &Path, timeout: f64) -> Option<i32> {
    use std::os::unix::process::CommandExt;

    let out = match std::fs::File::create(out_path) {
        Ok(file) => file,
        Err(exc) => {
            tracing::error!("schedule: could not write {}: {exc}", out_path.display());
            return Some(1);
        }
    };
    let err = out.try_clone().ok().map(std::process::Stdio::from);
    let child = std::process::Command::new("/bin/bash")
        .arg("-c")
        .arg(command)
        .stdout(std::process::Stdio::from(out))
        .stderr(err.unwrap_or_else(std::process::Stdio::null))
        .stdin(std::process::Stdio::null())
        .env_clear()
        .envs(safe_env())
        .current_dir(paths::home())
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(exc) => {
            tracing::error!("schedule: could not start the command: {exc}");
            return Some(1);
        }
    };
    let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(1)),
            Ok(None) if Instant::now() < deadline => {
                if interrupted() {
                    kill_group(child.id());
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                kill_group(child.id());
                let _ = child.wait();
                return None;
            }
            Err(exc) => {
                tracing::error!("schedule: waiting for the command: {exc}");
                return Some(1);
            }
        }
    }
}

/// End a command and everything it started: TERM first, KILL if it is still there.
fn kill_group(pid: u32) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let group = Pid::from_raw(pid as i32);
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        if killpg(group, signal).is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The environment a scheduled run gets: everything except the credentials this harness runs on.
fn safe_env() -> HashMap<String, String> {
    std::env::vars()
        .filter(|(name, _)| {
            !engine::HARNESS_SECRETS.contains(&name.as_str())
                && !(name.starts_with("OMPWIRE_GATEWAY_") && name.ends_with("_TOKEN"))
        })
        .collect()
}

fn interrupted() -> bool {
    INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed)
}

static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_term(_signal: libc::c_int) {
    INTERRUPTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn command_log_dir(name: &str) -> PathBuf {
    paths::schedule_logs_dir().join(name)
}

/// Drop a command's old output: past [`COMMAND_KEEP_DAYS`], or past [`COMMAND_KEEP_FILES`] runs.
fn prune(folder: &Path) {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(
            COMMAND_KEEP_DAYS.max(0) as u64 * 86_400,
        ))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut kept: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|ext| ext == "txt") != Some(true) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        if modified < cutoff {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        kept.push((modified, path));
    }
    if kept.len() <= COMMAND_KEEP_FILES {
        return;
    }
    // newest first: what is left after the cap is the run's own recent history
    kept.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, path) in kept.into_iter().skip(COMMAND_KEEP_FILES) {
        let _ = std::fs::remove_file(&path);
    }
}

fn run(name: &str) -> i32 {
    let item = match schedules::get(name) {
        Ok(item) => item,
        Err(exc) => {
            tracing::error!("schedule {name}: {exc}");
            return 1;
        }
    };
    if !item.command.is_empty() {
        return run_command(&item);
    }
    run_turn(&item)
}

/// `ompwire schedule _run <name>`: one unattended run, then exit.
pub fn main(name: &str) -> i32 {
    // SAFETY: a signal handler that only sets an atomic flag.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
    }
    let _ = logs::install("info", None);
    run(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn schedule(name: &str) -> schedules::Schedule {
        schedules::Schedule {
            name: name.to_string(),
            cron: "0 7 * * *".into(),
            prompt: "ringkas".into(),
            gateway: "telegram".into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_card_orders_cost_then_what_it_touched() {
        let mut run = RunMeta::ok();
        run.model = "zai/glm-5.1".into();
        run.thinking = "high".into();
        run.duration = 12.44;
        run.tools = 2;
        run.subagents = "ReadNote (sonic)".into();
        run.usage
            .insert("inputTokens".into(), serde_json::json!(1200));
        run.usage
            .insert("outputTokens".into(), serde_json::json!(300));

        let rows = meta(&schedule("morning"), &run);
        let labels: Vec<&str> = rows.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["model", "thinking", "took", "used", "token", "sent to"]
        );
        assert_eq!(rows[2].1, "12.4s");
        assert_eq!(rows[3].1, "2 tools · subagent ReadNote (sonic)");
        assert!(rows[4].1.ends_with(" in · 300 out"));
        assert_eq!(rows[5].1, "telegram · ephemeral");
    }

    #[test]
    fn one_tool_is_singular_and_a_session_says_session() {
        let mut run = RunMeta::ok();
        run.duration = 1.0;
        run.tools = 1;
        let mut item = schedule("pagi");
        item.ephemeral = false;
        let rows = meta(&item, &run);
        assert_eq!(rows[1].1, "1 tool");
        assert_eq!(rows[2].1, "telegram · session");
    }

    #[test]
    fn a_command_run_names_itself_as_a_command() {
        let mut item = schedule("disk");
        item.command = "~/bin/clean.sh".into();
        let run = RunMeta::ok();
        let rows = meta(&item, &run);
        assert_eq!(
            rows.last().expect("sent to").1,
            "telegram · command, no agent"
        );
    }

    #[test]
    fn the_error_line_keeps_the_tail_of_the_output() {
        let long = "x".repeat(COMMAND_TAIL + 100);
        let error = format!("exit 3\n{long}").trim().to_string();
        assert!(error.ends_with('x'));
        assert!(error.starts_with("exit 3"));
        assert!(error.chars().count() > COMMAND_TAIL);
    }

    #[test]
    fn the_run_folder_is_the_schedule_logs_one() {
        let _sandbox = crate::paths::Sandbox::new();
        assert_eq!(
            command_log_dir("disk"),
            paths::schedule_logs_dir().join("disk")
        );
    }

    #[test]
    fn an_old_output_file_is_pruned_and_a_fresh_one_is_kept() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("logs");
        std::fs::create_dir_all(&folder).expect("folder");
        let old = folder.join("old.txt");
        let fresh = folder.join("fresh.txt");
        std::fs::write(&old, "x").expect("old");
        std::fs::write(&fresh, "x").expect("fresh");
        let stale = std::time::SystemTime::now()
            - Duration::from_secs((COMMAND_KEEP_DAYS as u64 + 1) * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .expect("open")
            .set_modified(stale)
            .expect("mtime");
        prune(&folder);
        assert!(!old.exists());
        assert!(fresh.exists());
    }

    #[test]
    fn a_command_does_not_see_the_bot_tokens() {
        let _sandbox = crate::paths::Sandbox::new();
        // SAFETY: the sandbox serialises the tests that read the environment
        unsafe {
            std::env::set_var("TELEGRAM_BOT_TOKEN", "secret-a");
            std::env::set_var("OMPWIRE_GATEWAY_OPS_TOKEN", "secret-b");
        }
        let env = safe_env();
        assert!(!env.contains_key("TELEGRAM_BOT_TOKEN"));
        assert!(!env.contains_key("OMPWIRE_GATEWAY_OPS_TOKEN"));
        assert!(env.contains_key("PATH"));
        // SAFETY: as above
        unsafe {
            std::env::remove_var("TELEGRAM_BOT_TOKEN");
            std::env::remove_var("OMPWIRE_GATEWAY_OPS_TOKEN");
        }
    }

    #[test]
    fn a_command_that_prints_nothing_sends_nothing_and_keeps_its_output() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("out");
        std::fs::create_dir_all(&folder).expect("folder");
        let out = folder.join("run.txt");
        assert_eq!(run_shell("true", &out, 30.0), Some(0));
        assert_eq!(std::fs::read_to_string(&out).expect("output"), "");
    }

    #[test]
    fn what_a_command_prints_is_written_as_it_printed_it() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("out");
        std::fs::create_dir_all(&folder).expect("folder");
        let out = folder.join("run.txt");
        assert_eq!(
            run_shell("printf 'stok tersedia\\n<b>2 vCPU</b>\\n'", &out, 30.0),
            Some(0)
        );
        assert_eq!(
            std::fs::read_to_string(&out).expect("output"),
            "stok tersedia\n<b>2 vCPU</b>\n"
        );
    }

    #[test]
    fn a_failing_command_returns_its_exit_code_and_both_streams() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("out");
        std::fs::create_dir_all(&folder).expect("folder");
        let out = folder.join("run.txt");
        assert_eq!(
            run_shell("echo 'disk penuh' >&2; exit 3", &out, 30.0),
            Some(3)
        );
        assert!(
            std::fs::read_to_string(&out)
                .expect("output")
                .contains("disk penuh")
        );
    }

    #[test]
    fn a_command_that_runs_past_its_timeout_is_reported() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("out");
        std::fs::create_dir_all(&folder).expect("folder");
        let out = folder.join("run.txt");
        let started = Instant::now();
        assert_eq!(run_shell("sleep 5", &out, 0.3), None);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_timed_out_command_leaves_nothing_running() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("out");
        std::fs::create_dir_all(&folder).expect("folder");
        let out = folder.join("run.txt");
        let marker = sandbox.path().join("child-alive");
        assert_eq!(
            run_shell(
                &format!("(sleep 1.5; touch {}) & wait", marker.display()),
                &out,
                0.3
            ),
            None
        );
        std::thread::sleep(Duration::from_millis(2000));
        assert!(
            !marker.exists(),
            "the command's child kept running after the timeout"
        );
    }

    #[test]
    fn the_headless_surface_collects_subagents_instead_of_rendering_them() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let surface = HeadlessSurface::new();
        let card = JobCard {
            name: "ReadNote".into(),
            agent: "sonic".into(),
            ..Default::default()
        };
        assert_eq!(surface.jobs(std::slice::from_ref(&card), 1), "");
        let names = surface
            .subagents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        assert_eq!(names, vec!["ReadNote (sonic)"]);
        let sent = runtime.block_on(surface.post("anything", PostKind::Text));
        assert!(sent.expect("no flood").is_some());
    }

    #[test]
    fn a_cron_approval_maps_to_what_the_agent_accepts() {
        assert_eq!(schedules::agent_approval("yolo").expect("yolo"), "yolo");
        assert_eq!(schedules::agent_approval("write").expect("write"), "write");
        assert_eq!(schedules::agent_approval("ask").expect("ask"), "always-ask");
    }

    static CARD_API: std::sync::Mutex<Option<std::sync::Arc<crate::tg_surface::fake::FakeApi>>> =
        std::sync::Mutex::new(None);

    /// The real Telegram delivery over a recording Bot API: the card and its splitting are what
    /// these tests are about, and nothing leaves the process.
    fn card_delivery(_gateway: &gateways::Gateway) -> anyhow::Result<Box<dyn delivery::Delivery>> {
        let api = CARD_API
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .expect("a FakeApi was installed");
        Ok(Box::new(crate::tg_surface::TelegramDelivery::with_api(api)))
    }

    /// A gateway whose kind delivers through the recording Bot API, and the schedule saved so a
    /// run can record its status.
    fn card_rig(item: &schedules::Schedule) -> std::sync::Arc<crate::tg_surface::fake::FakeApi> {
        let api = crate::tg_surface::fake::FakeApi::new();
        *CARD_API.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(api.clone());
        delivery::register("card-telegram", card_delivery);
        gateways::save(&[gateways::Gateway {
            name: "ops".into(),
            kind: "card-telegram".into(),
            allowed: vec!["42".into()],
            ..gateways::Gateway::new("ops")
        }])
        .expect("gateway");
        schedules::save(&std::collections::BTreeMap::from([(
            item.name.clone(),
            item.clone(),
        )]))
        .expect("schedule");
        api
    }

    fn report_item(name: &str) -> schedules::Schedule {
        schedules::Schedule {
            name: name.into(),
            cron: "0 7 * * *".into(),
            prompt: "ringkas".into(),
            gateway: "ops".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_scheduled_result_is_delivered_as_a_card() {
        let _sandbox = crate::paths::Sandbox::new();
        let item = report_item("pagi");
        let api = card_rig(&item);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let sent = runtime
            .block_on(deliver(
                &item,
                "**selesai**",
                Vec::new(),
                Vec::new(),
                Some(&RunMeta::ok()),
            ))
            .expect("delivered");

        assert_eq!(sent, 1);
        let texts = api.texts();
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("pagi"), "{}", texts[0]);
        // the markdown answer is rendered, not pasted
        assert!(texts[0].contains("<b>selesai</b>"), "{}", texts[0]);
        match &api.calls()[0] {
            crate::tg_surface::fake::Call::Send { chat_id, .. } => assert_eq!(*chat_id, 42),
            other => panic!("expected a send, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_prompt_run_reports_the_failure_from_inside_its_own_runtime() {
        // run_turn enters a runtime and reports every failure from inside that block_on; a report
        // that enters a second runtime panics instead of sending, so the chat never learns
        let _sandbox = crate::paths::Sandbox::new();
        let item = report_item("pagi");
        let api = card_rig(&item);
        let mut run = RunMeta::ok();
        run.ok = false;
        run.word = "agent failed".to_string();
        run.error = "ACP command not found".to_string();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime");

        runtime.block_on(async {
            report_failure(&item, &run).await;
        });

        let texts = api.texts();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("pagi"), "{}", texts[0]);
        assert!(texts[0].contains("ACP command not found"), "{}", texts[0]);
    }

    #[test]
    fn a_long_scheduled_report_arrives_in_messages_telegram_accepts() {
        // a run's own report can outrun one message; a cut inside its code block would make
        // Telegram refuse the whole report, hours after the run
        let _sandbox = crate::paths::Sandbox::new();
        let item = report_item("pagi");
        let api = card_rig(&item);
        let report = format!(
            "## ringkasan\n\n```bash\n{}\n```",
            (0..300)
                .map(|i| format!("2026-10-26 07:{:02}:00 ERROR <nilai> & gagal", i % 60))
                .collect::<Vec<_>>()
                .join("\n")
        );

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let sent = runtime
            .block_on(deliver(
                &item,
                &report,
                Vec::new(),
                Vec::new(),
                Some(&RunMeta::ok()),
            ))
            .expect("delivered");

        let texts = api.texts();
        assert_eq!(sent, texts.len());
        assert!(texts.len() > 1, "one message cannot hold the report");
        for text in &texts {
            assert!(crate::mdrender::visible_length(text) <= 4096, "{text}");
            for tag in ["b", "i", "s", "pre", "code", "blockquote"] {
                assert_eq!(
                    text.matches(&format!("<{tag}")).count(),
                    text.matches(&format!("</{tag}>")).count(),
                    "unclosed {tag} in {text}"
                );
            }
        }
        assert!(texts[0].contains("<b>pagi</b>"), "{}", texts[0]);
        assert!(texts[0].contains("07:00:00"), "{}", texts[0]);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("07:59:00") && text.contains("ERROR")),
            "the tail of the report is missing"
        );
        assert!(
            texts.last().expect("last").ends_with("pagi</i>"),
            "the footer closes the card: {}",
            texts.last().expect("last")
        );
    }

    fn command_item(name: &str, command: &str) -> schedules::Schedule {
        schedules::Schedule {
            name: name.into(),
            cron: "0 7 * * *".into(),
            command: command.into(),
            gateway: "ops".into(),
            timeout: 60.0,
            ..Default::default()
        }
    }

    fn command_outputs(name: &str) -> Vec<std::path::PathBuf> {
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(command_log_dir(name))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().map(|ext| ext == "txt") == Some(true))
            .collect();
        files.sort();
        files
    }

    #[test]
    fn a_command_that_prints_nothing_sends_nothing() {
        // a watcher that found no change is silent; a message every quarter hour is noise
        let _sandbox = crate::paths::Sandbox::new();
        let item = command_item("job", "true");
        let api = card_rig(&item);

        assert_eq!(run_command(&item), 0);

        assert!(api.texts().is_empty(), "{:?}", api.texts());
        assert_eq!(
            schedules::get("job").expect("job").last_status,
            "ok · nothing to report"
        );
        assert!(
            command_outputs("job").is_empty(),
            "a silent run left a file: {:?}",
            command_outputs("job")
        );
    }

    #[test]
    fn what_a_command_prints_is_sent_as_written() {
        let _sandbox = crate::paths::Sandbox::new();
        let item = command_item("job", "printf 'stok tersedia\\n<b>2 vCPU</b>\\n'");
        let api = card_rig(&item);

        assert_eq!(run_command(&item), 0);

        assert_eq!(
            schedules::get("job").expect("job").last_status,
            "ok · 1 message(s)"
        );
        let texts = api.texts();
        assert!(texts[0].contains("stok tersedia"), "{}", texts[0]);
        // a run that exited 0 is a success card, not the failure card
        assert!(texts[0].contains("done"), "{}", texts[0]);
        assert!(!texts[0].contains("failed"), "{}", texts[0]);
        // output is text, not markup
        assert!(
            texts[0].contains("&lt;b&gt;2 vCPU&lt;/b&gt;"),
            "{}",
            texts[0]
        );
    }

    #[test]
    fn a_failing_command_reports_its_exit_code_and_output() {
        let _sandbox = crate::paths::Sandbox::new();
        let item = command_item("job", "echo 'disk penuh' >&2; exit 3");
        let api = card_rig(&item);

        assert_eq!(run_command(&item), 3);

        assert_eq!(
            schedules::get("job").expect("job").last_status,
            "failed: exit 3"
        );
        let texts = api.texts();
        assert!(texts[0].contains("exit 3"), "{}", texts[0]);
        assert!(texts[0].contains("disk penuh"), "{}", texts[0]);
    }

    #[test]
    fn a_failing_command_that_prints_nothing_is_still_reported() {
        // silence is healthy only when the run succeeded; a non-zero exit with no output is the
        // case a "no output, no message" rule would hide
        let _sandbox = crate::paths::Sandbox::new();
        let item = command_item("job", "exit 7");
        let api = card_rig(&item);

        assert_eq!(run_command(&item), 7);

        assert_eq!(
            schedules::get("job").expect("job").last_status,
            "failed: exit 7"
        );
        let texts = api.texts();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("exit 7"), "{}", texts[0]);
        assert!(texts[0].contains("failed"), "{}", texts[0]);
        // the failed run keeps its (empty) output: evidence that the failure came with none
        assert_eq!(command_outputs("job").len(), 1);
    }

    #[test]
    fn a_folder_of_too_many_runs_keeps_only_the_newest() {
        let sandbox = crate::paths::Sandbox::new();
        let folder = sandbox.path().join("logs");
        std::fs::create_dir_all(&folder).expect("folder");
        let total = COMMAND_KEEP_FILES + 40;
        let name = |index: usize| folder.join(format!("2026-01-01_00-00-{index:04}.txt"));
        for index in 0..total {
            std::fs::write(name(index), "x").expect("file");
            // one second apart, so "newest" is not a question of readdir order
            let stamp = std::time::SystemTime::now() - Duration::from_secs((total - index) as u64);
            std::fs::File::options()
                .write(true)
                .open(name(index))
                .expect("open")
                .set_modified(stamp)
                .expect("mtime");
        }

        prune(&folder);

        let left = std::fs::read_dir(&folder).expect("read").flatten().count();
        assert_eq!(left, COMMAND_KEEP_FILES);
        assert!(name(total - 1).exists(), "the newest run was pruned");
        assert!(!name(0).exists(), "the oldest run stayed");
    }

    #[test]
    fn a_command_runs_even_when_its_gateway_is_gone() {
        // the work matters more than the report: a cleanup whose gateway was renamed still cleans
        let sandbox = crate::paths::Sandbox::new();
        let marker = sandbox.path().join("cleaned");
        let item = command_item("job", &format!("touch {}; echo cleaned", marker.display()));
        schedules::save(&std::collections::BTreeMap::from([(
            item.name.clone(),
            item.clone(),
        )]))
        .expect("schedule");

        assert_eq!(run_command(&item), 75);

        assert!(marker.exists(), "the command did not run");
        let status = schedules::get("job").expect("job").last_status;
        assert!(status.starts_with("ok · report not sent"), "{status}");
        let out = command_outputs("job");
        assert_eq!(
            std::fs::read_to_string(out.last().expect("output")).expect("read"),
            "cleaned\n"
        );
    }
}
