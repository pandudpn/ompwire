//! Scheduled turns: one cron entry, one systemd timer, one process that exits when it is done.
//!
//! A schedule is a row in `schedules.toml`. Installing it writes two user units: a timer that
//! fires on the calendar and a `oneshot` service that runs exactly one turn. Between runs nothing
//! of ompwire is running; the cost of a schedule is a timer entry and about a kilobyte of text.
//!
//! Delivery is a property of the schedule, not a decision made at run time: an unattended turn
//! that picks its own destination is a mistake nobody is watching. `gateway` names which bot gets
//! the result, and the runner talks to the Bot API directly, so a result still arrives when that
//! gateway's poller is down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;

use crate::{gateways, paths, service};

pub const DEFAULT_TIMEZONE: &str = "Asia/Jakarta"; // the clock the bot already shows
pub const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
pub const FIELD_NAMES: [&str; 5] = ["minute", "hour", "day of month", "month", "day of week"];
pub const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// Something a user can fix, said plainly.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ScheduleError(pub String);

impl ScheduleError {
    fn new(message: impl Into<String>) -> ScheduleError {
        ScheduleError(message.into())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Schedule {
    pub name: String,
    pub cron: String,
    /// what runs: a prompt for the agent, or a shell command run with no agent and no model.
    /// Exactly one is set.
    pub prompt: String,
    pub command: String,
    pub calendar: String,
    pub gateway: String,
    /// a run leaves no session behind unless asked
    pub ephemeral: bool,
    /// what an unattended run may do without a human, in the words a person uses:
    /// ask (reads only), write (reads and file writes), yolo (everything)
    pub approval: String,
    /// seconds, also the unit's TimeoutStartSec
    pub timeout: f64,
    /// "0 7 * * *" means 07:00 here, not on the server's clock
    pub timezone: String,
    /// what the last run did, for /schedule to show
    pub last_status: String,
}

impl Default for Schedule {
    fn default() -> Schedule {
        Schedule {
            name: String::new(),
            cron: String::new(),
            prompt: String::new(),
            command: String::new(),
            calendar: String::new(),
            gateway: "telegram".to_string(),
            ephemeral: true,
            approval: "yolo".to_string(),
            timeout: 1800.0,
            timezone: DEFAULT_TIMEZONE.to_string(),
            last_status: String::new(),
        }
    }
}

impl Schedule {
    pub fn new(
        name: impl Into<String>,
        cron: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Schedule {
        Schedule {
            name: name.into(),
            cron: cron.into(),
            prompt: prompt.into(),
            ..Default::default()
        }
    }

    /// What `OnCalendar=` gets, zone included, or the reason this row has none.
    ///
    /// A cron row that does not translate is an error here. Writing it out as it stands gives a
    /// timer systemd refuses to load, and a timer that never fires reports nothing.
    pub fn calendar_spec(&self) -> Result<String, ScheduleError> {
        let expression = if self.calendar.is_empty() {
            to_on_calendar(&self.cron)?
        } else {
            self.calendar.clone()
        };
        Ok(if self.timezone.is_empty() {
            expression
        } else {
            format!("{expression} {}", self.timezone)
        })
    }

    /// The same expression as text for a person: `schedule show`, the notice after a run is
    /// created. A row that does not translate shows the text it holds, because a printout cannot
    /// fail; everything that writes a unit goes through [`Schedule::calendar_spec`] instead.
    pub fn on_calendar(&self) -> String {
        self.calendar_spec().unwrap_or_else(|_| {
            let expression = if self.calendar.is_empty() {
                self.cron.clone()
            } else {
                self.calendar.clone()
            };
            if self.timezone.is_empty() {
                expression
            } else {
                format!("{expression} {}", self.timezone)
            }
        })
    }
}

pub fn schedules_file() -> PathBuf {
    paths::schedules_file()
}

pub fn validate_name(name: &str) -> Result<String, ScheduleError> {
    let cleaned = name.trim().to_lowercase();
    let valid = {
        let bytes = cleaned.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 32
            && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    };
    if !valid {
        return Err(ScheduleError::new(
            "a name is 1-32 characters: lowercase letters, digits, dash or underscore",
        ));
    }
    Ok(cleaned)
}

fn cron_token_ok(token: &str) -> bool {
    if token == "*" {
        return true;
    }
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if let Some(step) = token.strip_prefix("*/") {
        return digits(step);
    }
    match token.split_once('-') {
        Some((low, tail)) => {
            let (high, step) = match tail.split_once('/') {
                Some((high, step)) => (high, Some(step)),
                None => (tail, None),
            };
            digits(low) && digits(high) && step.is_none_or(digits)
        }
        None => match token.split_once('/') {
            Some((value, step)) => digits(value) && digits(step),
            None => digits(token),
        },
    }
}

/// Cron with five fields to a systemd OnCalendar expression.
///
/// Refuses instead of guessing, and the result is checked against systemd's own parser before it
/// is written anywhere, so a schedule that installs is a schedule systemd understands.
pub fn parse(expr: &str) -> Result<String, ScheduleError> {
    let cleaned = expr.split_whitespace().collect::<Vec<_>>().join(" ");
    let parts: Vec<&str> = cleaned.split(' ').collect();
    if parts.len() != 5 {
        return Err(ScheduleError::new(
            "expected five fields (minute hour day month weekday); for systemd syntax like \
             'Mon..Fri 07:00' pass --on-calendar instead",
        ));
    }
    for (value, label) in parts.iter().zip(FIELD_NAMES) {
        for token in value.split(',') {
            if !cron_token_ok(token) {
                return Err(ScheduleError::new(format!(
                    "{label} '{value}' is not supported; use a number, list, range, or */step, \
                     or pass --on-calendar"
                )));
            }
        }
    }
    let time_spec = time_spec(parts[0], parts[1])?;
    let date_spec = date_spec(parts[2], parts[3])?;
    let weekday = weekday_spec(parts[4])?;
    Ok([weekday, date_spec, time_spec]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" "))
}

/// A cron field to sorted numbers: `9-17`, `1,5`, or a plain number. Steps are refused.
fn expand(value: &str) -> Result<Vec<i64>, ()> {
    let mut out: Vec<i64> = Vec::new();
    for token in value.split(',') {
        if token.contains('/') {
            return Err(());
        }
        if let Some((low, high)) = token.split_once('-') {
            let low: i64 = low.parse().map_err(|_| ())?;
            let high: i64 = high.parse().map_err(|_| ())?;
            out.extend(low..=high);
        } else {
            out.push(token.parse().map_err(|_| ())?);
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn expand_field(value: &str) -> Result<Vec<i64>, ScheduleError> {
    expand(value).map_err(|()| {
        ScheduleError::new(format!(
            "'{value}' with a step is not supported; use --on-calendar"
        ))
    })
}

fn time_spec(minute: &str, hour: &str) -> Result<String, ScheduleError> {
    if let Some(step) = hour.strip_prefix("*/") {
        // the step belongs in the hour field: 00/2 is every two hours, not every two minutes
        if minute.starts_with("*/") {
            return Err(ScheduleError::new(
                "two steps in one entry cannot be expressed; use --on-calendar",
            ));
        }
        let exacts = if minute == "*" {
            vec![0]
        } else {
            expand_field(minute)?
        };
        let step: i64 = step
            .parse()
            .map_err(|_| ScheduleError::new("invalid hour step"))?;
        return Ok(exacts
            .into_iter()
            .map(|part| format!("00/{step:02}:{part:02}:00"))
            .collect::<Vec<_>>()
            .join(","));
    }
    if hour == "*" {
        if let Some(step) = minute.strip_prefix("*/") {
            let step: i64 = step
                .parse()
                .map_err(|_| ScheduleError::new("invalid minute step"))?;
            return Ok(format!("*:00/{step:02}:00"));
        }
        if minute == "*" {
            return Ok("*:*:00".to_string());
        }
        let value: i64 = minute
            .parse()
            .map_err(|_| ScheduleError::new("invalid minute"))?;
        return Ok(format!("*:{value:02}:00"));
    }
    if minute.starts_with("*/") {
        return Err(ScheduleError::new(
            "a minute step needs every hour (minute */N hour *)",
        ));
    }
    let hours = expand_field(hour)?
        .into_iter()
        .map(|part| format!("{part:02}"))
        .collect::<Vec<_>>()
        .join(",");
    if minute == "*" {
        return Ok(format!("{hours}:*:00"));
    }
    let minutes = expand_field(minute)?
        .into_iter()
        .map(|part| format!("{part:02}"))
        .collect::<Vec<_>>()
        .join(",");
    // the list belongs inside the field, never between two whole clock specs: systemd refuses
    // "07:00:00,07:30:00" outright, so a timer built from it never fires
    Ok(format!("{hours}:{minutes}:00"))
}

fn date_spec(dom: &str, month: &str) -> Result<String, ScheduleError> {
    if dom.starts_with("*/") || month.starts_with("*/") || dom.contains('-') || month.contains('-')
    {
        return Err(ScheduleError::new(
            "day and month ranges or steps are not supported; use --on-calendar for those",
        ));
    }
    let day = if dom == "*" {
        "*".to_string()
    } else {
        format!(
            "{:02}",
            dom.parse::<i64>()
                .map_err(|_| ScheduleError::new("invalid day of month"))?
        )
    };
    let mon = if month == "*" {
        "*".to_string()
    } else {
        format!(
            "{:02}",
            month
                .parse::<i64>()
                .map_err(|_| ScheduleError::new("invalid month"))?
        )
    };
    Ok(format!("*-{mon}-{day}"))
}

fn weekday_spec(dow: &str) -> Result<String, ScheduleError> {
    if dow == "*" {
        return Ok(String::new());
    }
    let mut names: Vec<String> = Vec::new();
    for token in dow.split(',') {
        if let Some((start, end)) = token.split_once('-') {
            let start: i64 = start
                .parse()
                .map_err(|_| ScheduleError::new("invalid day of week"))?;
            let end: i64 = end
                .parse()
                .map_err(|_| ScheduleError::new("invalid day of week"))?;
            let low = weekday_number(start)?;
            let high = weekday_number(end)?;
            if high < low {
                return Err(ScheduleError::new(format!(
                    "weekday range '{token}' ends before it starts"
                )));
            }
            names.push(format!("{}..{}", WEEKDAYS[low], WEEKDAYS[high]));
        } else {
            let value: i64 = token
                .parse()
                .map_err(|_| ScheduleError::new("invalid day of week"))?;
            names.push(WEEKDAYS[weekday_number(value)?].to_string());
        }
    }
    Ok(names.join(","))
}

fn weekday_number(value: i64) -> Result<usize, ScheduleError> {
    if value == 7 {
        // cron accepts 7 for Sunday as well as 0
        return Ok(0);
    }
    if !(0..=6).contains(&value) {
        return Err(ScheduleError::new(format!(
            "day of week {value} is outside 0-7"
        )));
    }
    Ok(value as usize)
}

/// Cron to `OnCalendar=`, or the reason it does not translate.
pub fn to_on_calendar(expr: &str) -> Result<String, ScheduleError> {
    parse(expr)
}

/// Ask systemd whether it agrees. The real parser beats a second implementation of it.
pub fn validate_calendar(expression: &str) -> Result<(), ScheduleError> {
    if !paths::systemd_allowed() || which::which("systemd-analyze").is_err() {
        return Ok(());
    }
    let output = Command::new("systemd-analyze")
        .arg("calendar")
        .arg(expression)
        .stdin(Stdio::null())
        .output()
        .map_err(|exc| ScheduleError::new(format!("systemd-analyze could not run: {exc}")))?;
    if !output.status.success() {
        let text = if output.stderr.is_empty() {
            String::from_utf8_lossy(&output.stdout).to_string()
        } else {
            String::from_utf8_lossy(&output.stderr).to_string()
        };
        let detail = text.trim().lines().next().unwrap_or("invalid").to_string();
        return Err(ScheduleError::new(format!(
            "systemd rejects '{expression}': {detail}"
        )));
    }
    Ok(())
}

pub fn load() -> Result<BTreeMap<String, Schedule>, ScheduleError> {
    let path = schedules_file();
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let text = std::fs::read_to_string(&path).map_err(|exc| {
        ScheduleError::new(format!("{} is not valid TOML ({exc})", path.display()))
    })?;
    let data: toml::Value = toml::from_str(&text).map_err(|exc| {
        ScheduleError::new(format!("{} is not valid TOML ({exc})", path.display()))
    })?;
    let rows = match data.get("schedule").and_then(|value| value.as_table()) {
        Some(rows) => rows,
        None => return Ok(BTreeMap::new()),
    };
    let mut items = BTreeMap::new();
    for (name, row) in rows {
        let Some(row) = row.as_table() else { continue };
        let name = validate_name(name)?;
        items.insert(
            name.clone(),
            Schedule {
                name,
                cron: text_of(row.get("cron"), ""),
                calendar: text_of(row.get("calendar"), ""),
                prompt: text_of(row.get("prompt"), ""),
                command: text_of(row.get("command"), ""),
                gateway: text_of(row.get("gateway"), "telegram"),
                ephemeral: truthy(row.get("ephemeral"), true),
                approval: text_of(row.get("approval"), "yolo"),
                timeout: number_of(row.get("timeout"), 1800.0),
                timezone: text_of(row.get("timezone"), DEFAULT_TIMEZONE),
                last_status: text_of(row.get("last_status"), ""),
            },
        );
    }
    Ok(items)
}

fn text_of(value: Option<&toml::Value>, default: &str) -> String {
    match value {
        None => default.to_string(),
        Some(value) => crate::config::value_text(&crate::config::toml_to_json(value.clone())),
    }
}

fn truthy(value: Option<&toml::Value>, default: bool) -> bool {
    match value {
        None => default,
        Some(value) => crate::config::truthy(&crate::config::toml_to_json(value.clone())),
    }
}

fn number_of(value: Option<&toml::Value>, default: f64) -> f64 {
    let Some(value) = value else { return default };
    crate::config::as_f64(&crate::config::toml_to_json(value.clone())).unwrap_or(default)
}

pub fn render(items: &BTreeMap<String, Schedule>) -> String {
    let mut lines: Vec<String> = vec![
        "# ompwire schedules — written by `ompwire schedule add`".to_string(),
        String::new(),
    ];
    for (name, item) in items {
        lines.push(format!("[schedule.{name}]"));
        if !item.calendar.is_empty() {
            lines.push(format!("calendar = {}", toml_string(&item.calendar)));
        } else {
            lines.push(format!("cron = {}", toml_string(&item.cron)));
        }
        if !item.command.is_empty() {
            lines.push(format!("command = {}", toml_string(&item.command)));
        } else {
            lines.push(format!("prompt = {}", toml_string(&item.prompt)));
        }
        lines.push(format!("gateway = {}", toml_string(&item.gateway)));
        if !item.timezone.is_empty() {
            lines.push(format!("timezone = {}", toml_string(&item.timezone)));
        }
        lines.push(format!("ephemeral = {}", item.ephemeral));
        lines.push(format!("timeout = {}", fmt_g(item.timeout)));
        lines.push(format!("approval = {}", toml_string(&item.approval)));
        if !item.last_status.is_empty() {
            lines.push(format!("last_status = {}", toml_string(&item.last_status)));
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

fn toml_string(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
}

/// Python's `format(value, "g")`, which is what `schedules.toml` holds for a timeout.
fn fmt_g(value: f64) -> String {
    if !value.is_finite() {
        return format!("{value}");
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let magnitude = value.abs();
    if (1e-4..1e6).contains(&magnitude) {
        return format!("{value}");
    }
    let text = format!("{value:.5e}");
    let (mantissa, exponent) = text.split_once('e').unwrap_or((text.as_str(), "0"));
    let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
    let exponent: i32 = exponent.parse().unwrap_or(0);
    format!("{mantissa}e{exponent:+03}")
}

pub fn save(items: &BTreeMap<String, Schedule>) -> Result<PathBuf, ScheduleError> {
    save_to(items, &schedules_file())
}

/// A counter that gives every write its own temporary file, so two writers in one process do not
/// tread on a file the other is about to rename.
static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Replace a file in one step: a reader sees the old contents or the new ones, never a mix.
///
/// `std::fs::write` truncates before it writes, so a crash or a full disk in between leaves half a
/// `schedules.toml`; `load` then fails for every schedule in it, and every timer's run exits 1.
fn replace_file(path: &Path, body: &str) -> std::io::Result<()> {
    let sequence = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = path.with_extension(format!("tmp.{}.{sequence}", std::process::id()));
    match std::fs::write(&temp, body).and_then(|()| std::fs::rename(&temp, path)) {
        Ok(()) => Ok(()),
        Err(exc) => {
            let _ = std::fs::remove_file(&temp);
            Err(exc)
        }
    }
}

pub fn save_to(items: &BTreeMap<String, Schedule>, path: &Path) -> Result<PathBuf, ScheduleError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|exc| {
            ScheduleError::new(format!("could not create {}: {exc}", parent.display()))
        })?;
    }
    replace_file(path, &render(items))
        .map_err(|exc| ScheduleError::new(format!("could not write {}: {exc}", path.display())))?;
    Ok(path.to_path_buf())
}

pub const APPROVAL_MODES: [(&str, &str); 3] =
    [("ask", "always-ask"), ("write", "write"), ("yolo", "yolo")];

/// Map the three names a person uses to the four omp accepts.
pub fn agent_approval(value: &str) -> Result<String, ScheduleError> {
    let key = value.trim().to_lowercase();
    for (name, mapped) in APPROVAL_MODES {
        if key == name || key == mapped {
            return Ok(mapped.to_string());
        }
    }
    Err(ScheduleError::new(format!(
        "approval '{value}' is not one of: {}",
        APPROVAL_MODES.map(|(name, _)| name).join(", ")
    )))
}

#[derive(Debug, Clone)]
pub struct AddOptions<'a> {
    pub name: &'a str,
    pub cron: &'a str,
    pub prompt: &'a str,
    pub gateway: &'a str,
    pub ephemeral: bool,
    pub approval: &'a str,
    pub timeout: f64,
    pub calendar: &'a str,
    pub timezone: &'a str,
    pub command: &'a str,
}

impl<'a> AddOptions<'a> {
    pub fn new(name: &'a str, cron: &'a str) -> AddOptions<'a> {
        AddOptions {
            name,
            cron,
            prompt: "",
            gateway: "telegram",
            ephemeral: true,
            approval: "yolo",
            timeout: 1800.0,
            calendar: "",
            timezone: DEFAULT_TIMEZONE,
            command: "",
        }
    }
}

pub fn add(options: &AddOptions) -> Result<Schedule, ScheduleError> {
    let cleaned = validate_name(options.name)?;
    if options.prompt.trim().is_empty() == options.command.trim().is_empty() {
        return Err(ScheduleError::new(
            "a schedule needs either a prompt (an agent turn) or a command (a shell command, no \
             agent), not both",
        ));
    }
    let mut known: Vec<String> = gateways::load()
        .map_err(|exc| ScheduleError::new(exc.to_string()))?
        .into_iter()
        .map(|item| item.name)
        .collect();
    known.sort();
    if !known.is_empty() && !known.iter().any(|name| name == options.gateway) {
        return Err(ScheduleError::new(format!(
            "gateway '{}' does not exist; known gateways: {}",
            options.gateway,
            known.join(", ")
        )));
    }
    if !options.timezone.is_empty() {
        options.timezone.parse::<chrono_tz::Tz>().map_err(|exc| {
            ScheduleError::new(format!("unknown timezone '{}' ({exc})", options.timezone))
        })?;
    }
    let expression = if options.calendar.trim().is_empty() {
        parse(options.cron)?
    } else {
        options.calendar.trim().to_string()
    };
    let probe = format!("{expression} {}", options.timezone);
    validate_calendar(probe.trim())?;
    agent_approval(options.approval)?;
    // the whole load-change-save under the lock, as in `mark`: a lock around the write alone still
    // lets a run's status land between this load and this save and be overwritten
    let _lock = write_lock(&schedules_file())?;
    let mut items = load()?;
    if items.contains_key(&cleaned) {
        return Err(ScheduleError::new(format!(
            "schedule '{cleaned}' already exists; remove it first"
        )));
    }
    let item = Schedule {
        name: cleaned.clone(),
        cron: options.cron.to_string(),
        prompt: options.prompt.trim().to_string(),
        command: options.command.trim().to_string(),
        gateway: options.gateway.to_string(),
        ephemeral: options.ephemeral,
        approval: options.approval.to_string(),
        timeout: options.timeout,
        calendar: options.calendar.trim().to_string(),
        timezone: options.timezone.to_string(),
        last_status: String::new(),
    };
    items.insert(cleaned, item.clone());
    save(&items)?;
    Ok(item)
}

pub fn remove(name: &str) -> Result<Schedule, ScheduleError> {
    let _lock = write_lock(&schedules_file())?;
    let mut items = load()?;
    let Some(item) = items.remove(name) else {
        return Err(ScheduleError::new(format!("no schedule named '{name}'")));
    };
    save(&items)?;
    Ok(item)
}

pub fn get(name: &str) -> Result<Schedule, ScheduleError> {
    load()?
        .remove(name)
        .ok_or_else(|| ScheduleError::new(format!("no schedule named '{name}'")))
}

/// Take the write lock for `schedules.toml`, waiting for whoever holds it.
///
/// `mark`, `add` and `remove` each load the whole file, change it and write it back, and a timer's
/// run can finish while a schedule is being added: without this, one of the two writes is lost.
/// `flock` is released by the kernel when the holder exits, so a crash never leaves it stuck.
fn write_lock(path: &Path) -> Result<nix::fcntl::Flock<std::fs::File>, ScheduleError> {
    let lock_path = path.with_extension("lock");
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|exc| {
            ScheduleError::new(format!("could not create {}: {exc}", parent.display()))
        })?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        // the lock file holds no data, so an existing one is left alone
        .truncate(false)
        .create(true)
        .open(&lock_path)
        .map_err(|exc| {
            ScheduleError::new(format!("could not open {}: {exc}", lock_path.display()))
        })?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive).map_err(|(_, exc)| {
        ScheduleError::new(format!("could not lock {}: {exc}", lock_path.display()))
    })
}

/// Record what the last run did, so /schedule can show it without reading the journal.
pub fn mark(name: &str, status: &str) -> Result<(), ScheduleError> {
    let _lock = write_lock(&schedules_file())?;
    let mut items = load()?;
    if let Some(item) = items.get_mut(name) {
        item.last_status = status.chars().take(200).collect();
        save(&items)?;
    }
    Ok(())
}

pub fn unit_names(name: &str) -> (String, String) {
    (
        format!("ompwire-schedule-{name}.service"),
        format!("ompwire-schedule-{name}.timer"),
    )
}

/// One thing to run, capped so a runaway turn cannot hurt the rest of the machine.
pub fn render_service(
    item: &Schedule,
    config_path: &str,
    workdir: &str,
    command: &str,
    path: &str,
) -> String {
    let path = if path.is_empty() {
        service_path()
    } else {
        path.to_string()
    };
    [
        "[Unit]".to_string(),
        format!("Description=ompwire schedule {}", item.name),
        "After=network-online.target".to_string(),
        String::new(),
        "[Service]".to_string(),
        "Type=oneshot".to_string(),
        format!("ExecStart={command} schedule _run {}", item.name),
        format!("WorkingDirectory={workdir}"),
        // no EnvironmentFile: the run reads its gateway's token from that gateway's own folder
        // when it delivers, and the agent it starts must not inherit any bot token
        format!("Environment=OMPWIRE_CONFIG={config_path}"),
        // The agent is not on systemd's default path, so the unit carries the one this install
        // used. Without it the timer fires, the process starts, and the turn fails with
        // "ACP command not found" hours later, in a journal nobody is reading.
        format!("Environment=PATH={path}"),
        // no human is watching: a tool that needs approval is denied, not waited on
        format!("TimeoutStartSec={}", item.timeout as i64),
        "TimeoutStopSec=30".to_string(),
        "KillMode=control-group".to_string(),
        "MemoryMax=1G".to_string(),
        "CPUQuota=200%".to_string(),
        "Nice=10".to_string(),
        String::new(),
        "[Install]".to_string(),
        "WantedBy=default.target".to_string(),
        String::new(),
    ]
    .join("\n")
}
/// The timer unit, or the reason this row cannot have one.
pub fn render_timer(item: &Schedule) -> Result<String, ScheduleError> {
    let on_calendar = item.calendar_spec()?;
    Ok([
        "[Unit]".to_string(),
        format!(
            "Description=ompwire schedule {} ({})",
            item.name,
            describe(item)
        ),
        String::new(),
        "[Timer]".to_string(),
        format!("OnCalendar={on_calendar}"),
        // a machine that was off at the appointed hour still does the work once
        "Persistent=true".to_string(),
        "AccuracySec=1min".to_string(),
        format!("Unit={}", unit_names(&item.name).0),
        String::new(),
        "[Install]".to_string(),
        "WantedBy=timers.target".to_string(),
        String::new(),
    ]
    .join("\n"))
}

pub fn systemd_dir() -> PathBuf {
    paths::unit_dir()
}

fn service_path() -> String {
    service::service_path(&service::agent_command())
}

/// The config file an installed unit points the run at: the first one that exists.
fn config_path() -> String {
    for candidate in [
        paths::home().join(".config/ompwire/config.toml"),
        paths::home().join(".ompwire/config.toml"),
    ] {
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
    }
    String::new()
}

/// Write both units, then let systemd take it from there.
pub fn install(item: &Schedule) -> Result<(PathBuf, PathBuf), ScheduleError> {
    let directory = systemd_dir();
    std::fs::create_dir_all(&directory).map_err(|exc| {
        ScheduleError::new(format!("could not create {}: {exc}", directory.display()))
    })?;
    let (service_name, timer_name) = unit_names(&item.name);
    let service_unit = directory.join(service_name);
    let timer_unit = directory.join(timer_name);
    let body = render_service(
        item,
        &config_path(),
        &service::workdir(),
        &service::command_path(),
        &service_path(),
    );
    // rendered before anything is written: a row systemd would refuse must not leave a service
    // unit behind next to the timer it could not build
    let timer = render_timer(item)?;
    std::fs::write(&service_unit, body).map_err(|exc| {
        ScheduleError::new(format!("could not write {}: {exc}", service_unit.display()))
    })?;
    std::fs::write(&timer_unit, timer).map_err(|exc| {
        ScheduleError::new(format!("could not write {}: {exc}", timer_unit.display()))
    })?;
    Ok((service_unit, timer_unit))
}

fn systemctl(args: &[&str]) -> Option<std::process::Output> {
    if !paths::systemd_allowed() {
        return None;
    }
    Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
}

pub fn uninstall(name: &str) -> Vec<PathBuf> {
    let (service_name, timer_name) = unit_names(name);
    let _ = systemctl(&["--user", "disable", "--now", &timer_name]);
    let mut removed: Vec<PathBuf> = Vec::new();
    for unit in [timer_name, service_name] {
        let path = systemd_dir().join(unit);
        if path.exists() {
            let _ = std::fs::remove_file(&path);
            removed.push(path);
        }
    }
    let _ = systemctl(&["--user", "daemon-reload"]);
    removed
}

pub fn enable(name: &str) -> Result<(), ScheduleError> {
    let (_service, timer) = unit_names(name);
    if !paths::systemd_allowed() {
        return Ok(());
    }
    let _ = systemctl(&["--user", "daemon-reload"]);
    let Some(result) = systemctl(&["--user", "enable", "--now", &timer]) else {
        return Ok(());
    };
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr).trim().to_string();
        return Err(ScheduleError::new(format!(
            "systemd refused the timer: {stderr}"
        )));
    }
    Ok(())
}

/// When systemd says it will fire next, so /schedule can be trusted without the journal.
pub fn next_elapse(name: &str) -> String {
    let (_service, timer) = unit_names(name);
    match systemctl(&[
        "--user",
        "show",
        &timer,
        "-p",
        "NextElapseUSecRealtime",
        "--value",
    ]) {
        Some(output) => String::from_utf8_lossy(&output.stdout).trim().to_string(),
        None => String::new(),
    }
}

// ---------------------------------------------------------------- the marker
//
// The agent cannot call this file, so it proposes: `<<schedule: 0 7 * * * | prompt>>`, with an
// optional `gateway=name` part. The transport never creates anything from the marker alone. A
// schedule is a promise to run an agent later, and a model that misreads "every morning" as every
// minute would be discovered when the machine fills up, not when it happens. One button fixes that.

// own line only: explaining the marker in prose must not propose a timer
static MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*<<\s*schedule\s*:\s*(?P<body>[^>\n]+?)\s*>>").expect("marker regex")
});

/// The same marker, cut off mid-stream: everything from the opening `<<schedule:` on.
static PARTIAL_RE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?ims)^[ \t]*<<\s*schedule\s*:(?:(?!>>).)*\z")
        .expect("partial marker regex")
});

/// What the agent asked for, before anyone agreed to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proposal {
    pub cron: String,
    pub calendar: String,
    pub prompt: String,
    pub gateway: String,
}

impl Proposal {
    /// The expression to offer. A cron that does not translate keeps its text: the offer is
    /// checked against systemd before anything is installed, so this is a display path, not a
    /// write path.
    pub fn expression(&self) -> String {
        if self.calendar.is_empty() {
            to_on_calendar(&self.cron).unwrap_or_else(|_| self.cron.clone())
        } else {
            self.calendar.clone()
        }
    }
}

pub fn extract(text: &str) -> (String, Vec<Proposal>) {
    let mut proposals: Vec<Proposal> = Vec::new();
    for captures in MARKER_RE.captures_iter(text) {
        let body = captures.name("body").map(|m| m.as_str()).unwrap_or("");
        let parts: Vec<&str> = body.split('|').map(str::trim).collect();
        if parts.len() < 2 {
            continue;
        }
        let first = parts[0];
        let mut gateway = String::new();
        let mut kept: Vec<&str> = Vec::new();
        for part in &parts[1..] {
            if part.to_lowercase().starts_with("gateway=") {
                gateway = part
                    .split_once('=')
                    .map(|(_, value)| value.trim())
                    .unwrap_or("")
                    .to_string();
            } else {
                kept.push(part);
            }
        }
        let prompt = kept.join(" | ").trim().to_string();
        if prompt.is_empty() {
            continue;
        }
        let cron_like = {
            let words = first.split_whitespace().count();
            words == 5
                && first
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '*' | '/' | ',' | '-' | ' ' | '+'))
        };
        if cron_like {
            proposals.push(Proposal {
                cron: first.to_string(),
                prompt,
                gateway,
                ..Default::default()
            });
        } else {
            proposals.push(Proposal {
                calendar: first.to_string(),
                prompt,
                gateway,
                ..Default::default()
            });
        }
    }
    (
        MARKER_RE.replace_all(text, "").trim().to_string(),
        proposals,
    )
}

pub fn hide_partial(text: &str, final_: bool) -> String {
    let stripped = MARKER_RE.replace_all(text, "");
    if final_ {
        return stripped.trim().to_string();
    }
    PARTIAL_RE.replace_all(&stripped, "").trim_end().to_string()
}

/// The clocks a minute and hour field name, in the order cron fires them: `0,30 7,19` is four.
///
/// `None` when either field is something other than a plain number or a list of them; a step or a
/// range has its own sentence in `describe`.
fn clock_times(minute: &str, hour: &str) -> Option<Vec<String>> {
    let numbers = |value: &str| -> Option<Vec<i64>> {
        value
            .split(',')
            .map(|part| part.parse::<i64>().ok())
            .collect()
    };
    let hours = numbers(hour)?;
    let minutes = numbers(minute)?;
    Some(
        hours
            .iter()
            .flat_map(|hour| {
                minutes
                    .iter()
                    .map(move |minute| format!("{hour:02}:{minute:02}"))
            })
            .collect(),
    )
}

/// `07:00`, `07:00 and 07:30`, `07:00, 07:30 and 19:00`: the way a person lists times.
fn join_times(times: &[String]) -> String {
    match times {
        [] => String::new(),
        [only] => only.clone(),
        [head @ .., last] => format!("{} and {last}", head.join(", ")),
    }
}

/// The schedule in words, because `0 7 * * *` is a puzzle at seven in the morning.
pub fn describe(item: &Schedule) -> String {
    if !item.calendar.is_empty() {
        return item.calendar.clone();
    }
    let parts: Vec<&str> = item.cron.split_whitespace().collect();
    if parts.len() != 5 {
        return item.cron.clone();
    }
    let (minute, hour, dom, month, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    let clock = clock_times(minute, hour)
        .map(|times| join_times(&times))
        .unwrap_or_default();
    if let Some(step) = minute.strip_prefix("*/") {
        return format!("every {} minutes", step.parse::<i64>().unwrap_or(0));
    }
    if let Some(step) = hour.strip_prefix("*/") {
        let mut base = format!("every {} hours", step.parse::<i64>().unwrap_or(0));
        if digits(minute) {
            let value = minute.parse::<i64>().unwrap_or(0);
            if value != 0 {
                base.push_str(&format!(" at :{value:02}"));
            }
        }
        return base;
    }
    if clock.is_empty() {
        return item.cron.clone();
    }
    if dow == "1-5" && dom == "*" && month == "*" {
        return format!("weekdays at {clock}");
    }
    if dow == "0,6" && dom == "*" && month == "*" {
        return format!("weekends at {clock}");
    }
    if digits(dow)
        && dom == "*"
        && month == "*"
        && let Ok(index) = weekday_number(dow.parse::<i64>().unwrap_or(-1))
    {
        return format!("every {} at {clock}", DAYS[index]);
    }
    if digits(dom) && month == "*" && dow == "*" {
        return format!(
            "day {} of every month at {clock}",
            dom.parse::<i64>().unwrap_or(0)
        );
    }
    if digits(month) && dom == "*" && dow == "*" {
        return format!(
            "every day in month {} at {clock}",
            month.parse::<i64>().unwrap_or(0)
        );
    }
    if dom == "*" && month == "*" && dow == "*" {
        return format!("every day at {clock}");
    }
    format!("{} ({clock} {})", item.cron, item.timezone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;

    fn calendar(cron: &str) -> String {
        parse(cron).expect("cron translates")
    }

    #[test]
    fn cron_becomes_a_calendar_expression() {
        for (cron, expected) in [
            ("0 7 * * *", "*-*-* 07:00:00"),
            ("30 6 * * 1-5", "Mon..Fri *-*-* 06:30:00"),
            ("*/15 * * * *", "*-*-* *:00/15:00"),
            ("0 */6 * * *", "*-*-* 00/06:00:00"),
            ("15 * * * *", "*-*-* *:15:00"),
            ("0 7,19 * * *", "*-*-* 07,19:00:00"),
            ("0,30 7 * * *", "*-*-* 07:00,30:00"),
            ("0,30 7,19 * * *", "*-*-* 07,19:00,30:00"),
            ("0 9 * * 0", "Sun *-*-* 09:00:00"),
            ("0 9 * * 7", "Sun *-*-* 09:00:00"),
            ("0 9 1 * *", "*-*-01 09:00:00"),
            ("0 9 * 3 *", "*-03-* 09:00:00"),
            ("0 7 * * 1,3,5", "Mon,Wed,Fri *-*-* 07:00:00"),
        ] {
            assert_eq!(calendar(cron), expected, "{cron}");
        }
    }

    #[test]
    fn what_cannot_be_translated_is_refused_plainly() {
        for cron in [
            "* * * *",     // four fields
            "0 7 * * 9",   // no such weekday
            "0 7 1-5 * *", // a day range cron can do and this cannot
            "*/5 7 * * *", // a step that only makes sense with every hour
            "x y z a b",   // not cron at all
        ] {
            assert!(parse(cron).is_err(), "{cron} should be refused");
        }
    }

    #[test]
    fn the_clock_is_the_one_the_bot_shows() {
        let item = Schedule::new("morning", "0 7 * * *", "x");
        assert!(item.on_calendar().ends_with("Asia/Jakarta"));
        assert!(item.on_calendar().starts_with("*-*-* 07:00:00"));
    }

    #[test]
    fn a_systemd_expression_can_be_used_directly() {
        let item = Schedule {
            calendar: "Mon..Fri 07:00".into(),
            ..Schedule::new("weekday", "", "x")
        };
        assert_eq!(item.on_calendar(), "Mon..Fri 07:00 Asia/Jakarta");
    }

    #[test]
    fn saving_and_loading_round_trips() {
        let _sb = Sandbox::new();
        let item = Schedule {
            prompt: "ringkas \"repo\"\\semalam".into(),
            timeout: 600.0,
            ..Schedule::new("morning", "0 7 * * *", "")
        };
        save(&BTreeMap::from([("morning".to_string(), item)])).expect("save");
        let loaded = load().expect("load");

        assert_eq!(loaded.keys().cloned().collect::<Vec<_>>(), vec!["morning"]);
        let item = &loaded["morning"];
        assert_eq!(item.prompt, "ringkas \"repo\"\\semalam");
        assert_eq!(item.timeout, 600.0);
        assert!(item.ephemeral);
    }

    #[test]
    fn adds_and_marks_at_once_all_land() {
        // `add` rewrites the whole file as well: a schedule added while a timer's run records its
        // status must keep both the new row and the status
        let _sb = Sandbox::new();
        let mut items = BTreeMap::new();
        for index in 0..16 {
            let name = format!("job-{index:03}");
            items.insert(name.clone(), Schedule::new(name, "0 7 * * *", "x"));
        }
        save(&items).expect("save");

        let runs = 16;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(runs * 2));
        let mut threads: Vec<std::thread::JoinHandle<()>> = Vec::new();
        for index in 0..runs {
            let marker = barrier.clone();
            threads.push(std::thread::spawn(move || {
                marker.wait();
                mark(&format!("job-{index:03}"), &format!("ok · run {index}")).expect("mark");
            }));
            let adder = barrier.clone();
            threads.push(std::thread::spawn(move || {
                adder.wait();
                let name = format!("new-{index:03}");
                add(&AddOptions {
                    prompt: "x",
                    ..AddOptions::new(&name, "0 7 * * *")
                })
                .expect("add");
            }));
        }
        for thread in threads {
            thread.join().expect("join");
        }

        let loaded = load().expect("load");
        for index in 0..runs {
            assert!(
                loaded.contains_key(&format!("new-{index:03}")),
                "new-{index:03} was lost"
            );
            assert_eq!(
                loaded[&format!("job-{index:03}")].last_status,
                format!("ok · run {index}"),
                "job-{index:03} lost its status"
            );
        }
    }

    #[test]
    fn marks_from_several_runs_at_once_all_land() {
        // three schedules finished in the same second today, and each run rewrites the whole file
        // to record its own row: without a lock two overlapping marks lose one status
        let _sb = Sandbox::new();
        let mut items = BTreeMap::new();
        for index in 0..120 {
            let name = format!("job-{index:03}");
            items.insert(name.clone(), Schedule::new(name, "0 7 * * *", "x"));
        }
        save(&items).expect("save");

        let runs = 24;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(runs));
        let threads: Vec<std::thread::JoinHandle<()>> = (0..runs)
            .map(|index| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    mark(&format!("job-{index:03}"), &format!("ok · run {index}")).expect("mark");
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("join");
        }

        let loaded = load().expect("load");
        for index in 0..runs {
            let name = format!("job-{index:03}");
            assert_eq!(
                loaded[&name].last_status,
                format!("ok · run {index}"),
                "{name} lost its status"
            );
        }
        let stray: Vec<String> = std::fs::read_dir(schedules_file().parent().expect("config dir"))
            .expect("read")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(stray.is_empty(), "writes left temporary files: {stray:?}");
    }

    #[test]
    fn names_are_checked() {
        assert_eq!(validate_name(" Morning-1 ").expect("ok"), "morning-1");
        for bad in ["", "has space", "UPPER!", &"x".repeat(40)] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn adding_the_same_name_twice_is_refused() {
        let _sb = Sandbox::new();
        add(&AddOptions {
            prompt: "ringkas repo",
            ..AddOptions::new("morning", "0 7 * * *")
        })
        .expect("add");
        let error = add(&AddOptions {
            prompt: "other",
            ..AddOptions::new("morning", "0 8 * * *")
        })
        .expect_err("second add");
        assert!(error.to_string().contains("already exists"), "{error}");
    }

    #[test]
    fn an_unknown_gateway_is_refused() {
        let _sb = Sandbox::new();
        gateways::save(&[gateways::Gateway::new("telegram")]).expect("save gateways");
        let error = add(&AddOptions {
            prompt: "x",
            gateway: "nope",
            ..AddOptions::new("morning", "0 7 * * *")
        })
        .expect_err("unknown gateway");
        assert!(error.to_string().contains("does not exist"), "{error}");
    }

    #[test]
    fn the_service_unit_is_capped_and_runs_one_turn() {
        let item = Schedule {
            timeout: 600.0,
            ..Schedule::new("morning", "0 7 * * *", "x")
        };
        let unit = render_service(
            &item,
            "/etc/ompwire/config.toml",
            "/home/you",
            "/usr/local/bin/ompwire",
            "",
        );

        assert!(unit.contains("Type=oneshot"));
        assert!(!unit.contains("EnvironmentFile")); // no bot token for the agent the run starts
        assert!(unit.contains("ExecStart=/usr/local/bin/ompwire schedule _run morning"));
        assert!(unit.contains("TimeoutStartSec=600"));
        assert!(unit.contains("MemoryMax=1G"));
        assert!(unit.contains("KillMode=control-group"));
    }

    #[test]
    fn the_unit_carries_a_path_so_the_agent_is_findable() {
        // Found by running it: the timer fired, the process started, and the turn died with
        // "ACP command not found: omp" because a user unit does not inherit the shell's PATH.
        let item = Schedule::new("morning", "0 7 * * *", "x");
        let unit = render_service(
            &item,
            "/c.toml",
            "/home/you",
            "/usr/bin/ompwire",
            "/home/you/.local/bin:/usr/bin:/bin",
        );

        assert!(unit.contains("Environment=PATH=/home/you/.local/bin:/usr/bin:/bin"));
    }

    #[test]
    fn the_timer_catches_a_missed_run() {
        let item = Schedule::new("morning", "0 7 * * *", "x");
        let unit = render_timer(&item).expect("timer");

        assert!(unit.contains("OnCalendar=*-*-* 07:00:00 Asia/Jakarta"));
        assert!(unit.contains("Persistent=true"));
        assert!(unit.contains("Unit=ompwire-schedule-morning.service"));
    }

    #[test]
    fn unit_names_are_derived_from_the_schedule_name() {
        assert_eq!(
            unit_names("morning"),
            (
                "ompwire-schedule-morning.service".to_string(),
                "ompwire-schedule-morning.timer".to_string()
            )
        );
    }

    #[test]
    fn a_marker_becomes_a_proposal_and_leaves_the_text_alone() {
        let text = "siap, saya jadwalkan.\n\
                    <<schedule: 0 7 * * * | ringkas repo semalam>>\n\
                    dan ini untuk bot kerja:\n\
                    <<schedule: Mon..Fri 07:00 | gateway=telegram-work | cek deploy>>";
        let (clean, proposals) = extract(text);

        assert!(!clean.contains("<<schedule"));
        assert!(clean.starts_with("siap, saya jadwalkan."));
        assert_eq!(
            proposals.iter().map(|p| p.cron.clone()).collect::<Vec<_>>(),
            vec!["0 7 * * *", ""]
        );
        assert_eq!(proposals[0].prompt, "ringkas repo semalam");
        assert_eq!(proposals[0].expression(), "*-*-* 07:00:00");
        assert_eq!(proposals[1].gateway, "telegram-work");
        assert_eq!(proposals[1].expression(), "Mon..Fri 07:00");
    }

    #[test]
    fn a_marker_without_a_prompt_is_ignored() {
        let (_clean, proposals) = extract("<<schedule: 0 7 * * *>>");
        assert!(proposals.is_empty());
    }

    #[test]
    fn a_half_written_marker_is_hidden_while_streaming() {
        assert_eq!(hide_partial("ok\n<<schedule: 0 7 *", false), "ok");
        assert_eq!(hide_partial("ok\n<<schedule: 0 7 * * * | x>>", true), "ok");
    }

    #[test]
    fn approval_names_map_to_what_the_agent_accepts() {
        for (name, expected) in [
            ("ask", "always-ask"),
            ("write", "write"),
            ("yolo", "yolo"),
            ("ALWAYS-ASK", "always-ask"),
        ] {
            assert_eq!(agent_approval(name).expect("mapped"), expected);
        }
    }

    #[test]
    fn an_unknown_approval_is_refused() {
        let error = agent_approval("deny").expect_err("refused");
        assert!(error.to_string().contains("is not one of"), "{error}");
    }

    #[test]
    fn the_timezone_must_exist() {
        let _sb = Sandbox::new();
        let error = add(&AddOptions {
            prompt: "x",
            timezone: "Mars/Olympus",
            ..AddOptions::new("morning", "0 7 * * *")
        })
        .expect_err("unknown timezone");
        assert!(error.to_string().contains("unknown timezone"), "{error}");
    }

    #[test]
    fn installing_writes_both_units() {
        let _sb = Sandbox::new();
        let item = add(&AddOptions {
            prompt: "ringkas repo",
            ..AddOptions::new("morning", "0 7 * * *")
        })
        .expect("add");
        let (service_unit, timer_unit) = install(&item).expect("install");
        enable(&item.name).expect("no systemd here, so nothing to enable");

        assert!(service_unit.exists() && timer_unit.exists());
        let timer = std::fs::read_to_string(&timer_unit).expect("timer unit");
        assert!(timer.contains("OnCalendar=*-*-* 07:00:00 Asia/Jakarta"));
    }

    #[test]
    fn a_schedule_says_itself_in_words() {
        for (cron, words) in [
            ("0 7 * * *", "every day at 07:00"),
            ("30 6 * * 1-5", "weekdays at 06:30"),
            ("*/15 * * * *", "every 15 minutes"),
            ("0 */6 * * *", "every 6 hours"),
            ("0 9 * * 0", "every Sunday at 09:00"),
            ("0 9 1 * *", "day 1 of every month at 09:00"),
            ("0 0 * * 0,6", "weekends at 00:00"),
            ("0,30 7 * * *", "every day at 07:00 and 07:30"),
            ("0 7,19 * * *", "every day at 07:00 and 19:00"),
            (
                "0,30 7,19 * * *",
                "every day at 07:00, 07:30, 19:00 and 19:30",
            ),
        ] {
            assert_eq!(describe(&Schedule::new("x", cron, "p")), words, "{cron}");
        }
    }

    #[test]
    fn an_explicit_calendar_is_shown_as_written() {
        let item = Schedule {
            calendar: "Mon..Fri 07:00".into(),
            ..Schedule::new("x", "", "p")
        };
        assert_eq!(describe(&item), "Mon..Fri 07:00");
    }

    #[test]
    fn hour_and_minute_ranges_expand_into_the_calendar() {
        assert_eq!(
            calendar("0 9-17 * * *"),
            "*-*-* 09,10,11,12,13,14,15,16,17:00:00"
        );
        assert_eq!(calendar("15,45 2 * * *"), "*-*-* 02:15,45:00");
    }

    #[test]
    fn a_stepped_hour_range_is_refused_with_direction_not_a_traceback() {
        let error = parse("0 9-17/2 * * *").expect_err("refused");
        assert!(error.to_string().contains("--on-calendar"), "{error}");
    }

    #[test]
    fn a_list_of_times_is_something_systemd_accepts() {
        // the machine's own parser, not a second implementation of it: a comma between two whole
        // clock specs is refused outright, and a refused OnCalendar is a timer that never fires
        if which::which("systemd-analyze").is_err() {
            return;
        }
        for cron in [
            "0,30 7 * * *",
            "0 7,19 * * *",
            "0,30 7,19 * * *",
            "0 9-17 * * *",
            "15,45 2 * * *",
        ] {
            let expression = calendar(cron);
            let output = Command::new("systemd-analyze")
                .args(["calendar", &expression])
                .stdin(Stdio::null())
                .output()
                .expect("systemd-analyze");
            assert!(
                output.status.success(),
                "{cron} -> {expression}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
    }

    #[test]
    fn a_row_that_does_not_translate_is_refused_instead_of_written() {
        // a hand-edited row, or one an older version wrote: its cron text in OnCalendar is a
        // timer systemd rejects, and nothing else says so
        let _sb = Sandbox::new();
        let item = Schedule {
            cron: "0,30 7 * * 9".into(),
            ..Schedule::new("broken", "0,30 7 * * 9", "p")
        };
        assert!(to_on_calendar(&item.cron).is_err());
        assert!(render_timer(&item).is_err());
        assert!(install(&item).is_err());
        let (service, timer) = unit_names("broken");
        assert!(
            !systemd_dir().join(&timer).exists(),
            "a refused row wrote {timer}"
        );
        assert!(
            !systemd_dir().join(&service).exists(),
            "a refused row wrote {service}"
        );
        // showing it is still possible: a printout cannot fail
        assert!(item.on_calendar().contains("0,30 7 * * 9"));
    }

    #[test]
    fn a_command_schedule_round_trips_without_a_prompt() {
        let _sb = Sandbox::new();
        let item = Schedule {
            command: "~/bin/clean.sh --dry \"run\"".into(),
            ..Schedule::new("disk", "30 3 * * *", "")
        };
        save(&BTreeMap::from([("disk".to_string(), item)])).expect("save");
        let item = get("disk").expect("load");
        assert_eq!(item.command, "~/bin/clean.sh --dry \"run\"");
        assert_eq!(item.prompt, "");
    }

    #[test]
    fn a_schedule_needs_exactly_one_of_prompt_and_command() {
        let _sb = Sandbox::new();
        for (prompt, command) in [("", ""), ("ringkas", "echo x")] {
            let error = add(&AddOptions {
                prompt,
                command,
                ..AddOptions::new("job", "0 7 * * *")
            })
            .expect_err("refused");
            assert!(error.to_string().contains("either a prompt"), "{error}");
        }
    }

    #[test]
    fn a_timeout_is_written_the_way_python_wrote_it() {
        assert_eq!(fmt_g(1800.0), "1800");
        assert_eq!(fmt_g(600.0), "600");
        assert_eq!(fmt_g(0.5), "0.5");
        assert_eq!(fmt_g(1.5), "1.5");
    }
}
