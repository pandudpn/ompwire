//! Port of src/ompwire/__main__.py: `ompwire <command>`.
//!
//! `ompwire` on its own prints the help; `ompwire chat` starts an interactive session. Every
//! command carries examples, because the help is the first thing a new machine shows and it
//! should answer the question without a README open.
//!
//! The table below is the single source of truth: clap parses from it and the help text is
//! rendered from it in argparse's layout, so `ompwire help` reads exactly like the Python it
//! replaces.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Arg, ArgAction, Command as Clap};
use serde_json::Value;

use crate::config::{self, Config};
use crate::gateways;

/// One command-line option, declared the way argparse's `add_argument` declares it.
struct Opt {
    id: &'static str,
    short: Option<char>,
    long: &'static str,
    /// the value's name; empty means argparse's default (`DEST` or `{a,b}`)
    metavar: &'static str,
    help: &'static str,
    choices: &'static [&'static str],
    /// `false` for `store_true`
    value: bool,
    default: &'static str,
}

impl Opt {
    const fn flag(id: &'static str, long: &'static str, help: &'static str) -> Opt {
        Opt {
            id,
            short: None,
            long,
            metavar: "",
            help,
            choices: &[],
            value: false,
            default: "",
        }
    }

    const fn value(id: &'static str, long: &'static str, help: &'static str) -> Opt {
        Opt {
            value: true,
            ..Opt::flag(id, long, help)
        }
    }

    const fn short(mut self, short: char) -> Opt {
        self.short = Some(short);
        self
    }

    const fn metavar(mut self, metavar: &'static str) -> Opt {
        self.metavar = metavar;
        self
    }

    const fn choices(mut self, choices: &'static [&'static str]) -> Opt {
        self.choices = choices;
        self
    }

    const fn default(mut self, default: &'static str) -> Opt {
        self.default = default;
        self
    }
}

/// One positional argument.
struct Pos {
    name: &'static str,
    help: &'static str,
    choices: &'static [&'static str],
    default: &'static str,
    /// `nargs="?"`: `[name]` in the usage line
    optional: bool,
}

/// One command: its help line in the parent's list, its own description and examples.
struct Spec {
    name: &'static str,
    help: &'static str,
    description: &'static str,
    /// the raw block after the options, `examples:` included
    epilog: &'static str,
    opts: &'static [Opt],
    pos: &'static [Pos],
    /// the top-level command list; empty everywhere else
    subs: &'static [Spec],
}

const ACTION_CHOICES: &[&str] = &["list", "add", "remove", "rm", "run", "show", "_run"];
const GATEWAY_ACTIONS: &[&str] = &[
    "list", "remove", "rm", "start", "update", "stop", "restart", "status", "logs", "types", "_run",
];
const APPROVAL_CHOICES: &[&str] = &["ask", "write", "yolo"];
const GROUP_MODE_CHOICES: &[&str] = &["", "mention", "all", "read"];
const OWN_APPROVAL_CHOICES: &[&str] = &["", "write", "yolo", "inherit"];
const THINKING_CHOICES: &[&str] = &[
    "", "off", "auto", "minimal", "low", "medium", "high", "xhigh", "inherit",
];
const ON_OFF_CHOICES: &[&str] = &["", "on", "off", "inherit"];

const TOP_EPILOG: &str = "\
common flows:
  ompwire setup                     first machine: check the agent, write config and .env
  ompwire doctor                    verify agent, store and each gateway credential
  ompwire gateway list              bots, credentials and whether they run
  ompwire gateway start             pick a platform, add or update a bot, run it
  ompwire gateway remove            remove a bot; keep or delete its sessions and log
  ompwire gateway logs telegram     follow its journal
  ompwire update [--edge]           newest release, or the tip of main (restarts gateways)
  ompwire restart                   restart the gateway without updating
  ompwire status                    settings and whether the gateway is running
  ompwire chat                      chat with the agent from this terminal
  ompwire uninstall --dry-run       see what uninstalling would remove

config: ~/.config/ompwire/config.toml, one folder per bot in ~/.config/ompwire/gateways/
state:  beside it: gateways/<bot>/ (sessions, log), cli/ for ompwire chat
";

const GATEWAY_DESCRIPTION: &str = "\
A gateway is one bot on one platform: its own credential, its own allow list, its own systemd \
unit and its own folders. `start` does everything: pick a platform, pick or add a profile, check \
the credential with the platform, write the unit, start it. Run it again to restart, or to \
replace a credential. `update` changes an existing gateway on any platform: its groups (picked \
by name from the chats it has seen), the mode it answers in there, and its own settings over \
config.toml. A flag set to `inherit` falls back to config.toml. `remove` asks which gateway and \
how far: keep its sessions and log, or delete everything.

actions:
  start [NAME]    add a gateway or replace its credential, then run it
  update [NAME]   change groups, group mode and its own settings; a menu, or flags
  remove [NAME]   remove a gateway; asks which, and confirms by name
  list            gateways, bot identity, allow list, unit state
  status [NAME]   unit path, state and where its logs are
  stop NAME       stop it and keep it down after a reboot
  restart NAME    rewrite the unit, then restart it
  logs NAME       its last 40 journal lines
  types           platforms this version knows, and which run today";

const NO_COMMAND_HINT: &str = "\nRun `ompwire chat` to talk to the agent.";

const CHAT_OPTS: &[Opt] = &[
    Opt::value(
        "query",
        "query",
        "one-shot prompt, print the answer and exit",
    )
    .short('q'),
    Opt::value("cwd", "cwd", "agent working directory"),
    Opt::value("key", "key", "session key (default: cli:<cwd>)"),
];
const UPDATE_OPTS: &[Opt] = &[
    Opt::flag("edge", "edge", "track the latest commit on main"),
    Opt::flag("stable", "stable", "track the newest release (default)"),
    Opt::flag("check", "check", "report what an update would do"),
    Opt::flag("force", "force", "for a source checkout, run git checkout"),
    Opt::flag(
        "no_restart",
        "no-restart",
        "leave a running gateway alone instead of restarting it",
    ),
];
const SETUP_OPTS: &[Opt] = &[
    Opt::flag("yes", "yes", "accept the defaults, no prompts"),
    Opt::flag("force", "force", "rewrite an existing config"),
    Opt::flag(
        "install_omp",
        "install-omp",
        "run the official omp installer without asking",
    ),
];
const UNINSTALL_OPTS: &[Opt] = &[
    Opt::flag("yes", "yes", "remove without asking"),
    Opt::flag("dry_run", "dry-run", "show what would be removed"),
    Opt::flag(
        "keep_config",
        "keep-config",
        "leave config.toml, schedules and each gateway's definition and token in place",
    ),
    Opt::flag("force", "force", "stop a running gateway before removing"),
];
const SCHEDULE_OPTS: &[Opt] = &[
    Opt::value("cron", "cron", "add: five cron fields, e.g. \"0 7 * * *\""),
    Opt::value(
        "on_calendar",
        "on-calendar",
        "add: a systemd expression for what cron cannot say, e.g. \"Mon..Fri 07:00\"",
    ),
    Opt::value("prompt", "prompt", "add: what the agent is asked each time"),
    Opt::value(
        "command",
        "command",
        "add: a shell command to run instead of an agent turn; what it prints is sent, nothing \
         printed sends nothing",
    ),
    Opt::value("gateway", "gateway", "add: which bot receives the result").default("telegram"),
    Opt::value(
        "timezone",
        "timezone",
        "add: the clock the cron fields are read in",
    )
    .default("Asia/Jakarta"),
    Opt::flag(
        "keep_session",
        "keep-session",
        "add: persist the session instead of running ephemeral",
    ),
    Opt::value(
        "approval",
        "approval",
        "add: what the run may do unattended. ask=reads only, write=reads and file writes, \
         yolo=everything (default)",
    )
    .choices(APPROVAL_CHOICES)
    .default("yolo"),
    Opt::value("timeout", "timeout", "add: seconds per run").default("1800.0"),
    Opt::flag(
        "no_start",
        "no-start",
        "add: write the schedule without installing the timer",
    ),
];
const GATEWAY_OPTS: &[Opt] = &[
    Opt::value(
        "name_flag",
        "name",
        "start: gateway name (same as the positional name)",
    )
    .metavar("NAME"),
    Opt::value(
        "platform",
        "platform",
        "start: which platform (gateway types lists them)",
    ),
    Opt::value(
        "allowed",
        "allowed",
        "start: who may talk to it, comma separated (Telegram user ids, WhatsApp phone numbers)",
    ),
    Opt::value(
        "groups",
        "groups",
        "start, update: groups and Telegram channels it listens in, comma separated; id:mode \
         gives one its own mode (\"\" lists none)",
    ),
    Opt::value(
        "group_mode",
        "group-mode",
        "start, update: in those chats, answer an @mention or reply (mention), every message \
         (all), or nothing (read)",
    )
    .choices(GROUP_MODE_CHOICES),
    Opt::flag(
        "relink",
        "relink",
        "start, whatsapp: link a new device even when one is linked",
    ),
    Opt::value(
        "pair_phone",
        "pair-phone",
        "start, whatsapp: link with a pairing code sent to this number instead of a QR",
    ),
    Opt::value(
        "token",
        "token",
        "start: the credential itself (prefer --token-stdin)",
    ),
    Opt::flag(
        "token_stdin",
        "token-stdin",
        "start: read the credential from stdin",
    ),
    Opt::value(
        "model",
        "model",
        "start, update: this gateway's own model (provider/id, or inherit)",
    ),
    Opt::value(
        "cwd",
        "cwd",
        "start, update: this gateway's own working directory (or inherit)",
    ),
    Opt::value(
        "approval",
        "approval",
        "start, update: this gateway's own approval mode",
    )
    .choices(OWN_APPROVAL_CHOICES),
    Opt::value(
        "thinking",
        "thinking",
        "update: this gateway's thinking level",
    )
    .choices(THINKING_CHOICES),
    Opt::value(
        "reasoning",
        "reasoning",
        "update: show the agent's thinking in direct chats",
    )
    .choices(ON_OFF_CHOICES),
    Opt::value(
        "verbose",
        "verbose",
        "update: show activity (trace, todo list, notices) in direct chats",
    )
    .choices(ON_OFF_CHOICES),
    Opt::flag(
        "purge",
        "purge",
        "remove --yes: also delete the gateway's sessions and log",
    ),
    Opt::flag(
        "no_start",
        "no-start",
        "start: save the gateway and credential, do not start it; update: save, do not restart it",
    ),
    Opt::flag(
        "force",
        "force",
        "start: write the unit even when a check fails; remove: even when a schedule reports to it",
    ),
    Opt::flag(
        "yes",
        "yes",
        "start, remove: no prompts; fail instead of asking",
    ),
];

static COMMANDS: &[Spec] = &[
    Spec {
        name: "help",
        help: "show help for a command",
        description: "Show the command list, or the help of one command.",
        epilog: "examples:\n  ompwire help\n  ompwire help setup",
        opts: &[],
        pos: &[Pos {
            name: "topic",
            help: "command to explain",
            choices: &[],
            default: "",
            optional: true,
        }],
        subs: &[],
    },
    Spec {
        name: "chat",
        help: "talk to the agent from this terminal",
        description: "Interactive chat in this terminal. The session key defaults to cli:<cwd>, \
                      so a directory keeps its own conversation.",
        epilog: "examples:\n  ompwire chat\n  ompwire chat -q \"summarise this repo\"\n  \
                 ompwire chat --cwd ~/proj",
        opts: CHAT_OPTS,
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "doctor",
        help: "verify the agent, the session store and the bot token",
        description: "Checks every dependency the transport needs and prints one line per check.",
        epilog: "examples:\n  ompwire doctor",
        opts: &[],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "sessions",
        help: "list recorded sessions",
        description: "Show the chat_key to sessionId mapping and how long ago each was used.",
        epilog: "examples:\n  ompwire sessions",
        opts: &[],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "config",
        help: "show resolved configuration",
        description: "Print the merged config with secrets masked, plus the search paths.",
        epilog: "examples:\n  ompwire config",
        opts: &[],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "update",
        help: "update to the newest release (or the tip of main)",
        description: "Uses whichever installer owns this copy (uv tool, pipx, or a git checkout).",
        epilog: "examples:\n  ompwire update\n  ompwire update --edge\n  ompwire update --check",
        opts: UPDATE_OPTS,
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "setup",
        help: "check for omp, then write the agent config",
        description: "In order: agent, provider and model, thinking, mode, yolo, cwd, MCP. The \
                      gateway and its token are not part of setup: use `ompwire gateway start`.",
        epilog: "examples:\n  ompwire setup\n  ompwire setup --yes\n  ompwire setup --force \
                 --install-omp",
        opts: SETUP_OPTS,
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "uninstall",
        help: "remove ompwire: config, state, data, package",
        description: "Removes only what ompwire created. ~/.omp (agent sessions, credentials, \
                      MCP config) is never touched.",
        epilog: "examples:\n  ompwire uninstall --dry-run\n  ompwire uninstall\n  ompwire \
                 uninstall --keep-config",
        opts: UNINSTALL_OPTS,
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "schedule",
        help: "run one turn or one command on a timer, unattended",
        description: "A schedule is a cron entry plus a systemd timer: no daemon, no cost \
                      between runs. The result goes to the gateway named in the schedule, so an \
                      unattended run never picks its own destination. A --prompt schedule runs \
                      one agent turn; runs are ephemeral and refuse approval-needing tools \
                      unless --yolo is given. A --command schedule runs a shell command with no \
                      agent and no model and sends what it printed: nothing printed sends \
                      nothing, a failure sends its exit code and output.",
        epilog: "examples:\n  ompwire schedule add morning --cron \"0 7 * * *\" --prompt \"ringkas \
                 repo semalam\"\n  ompwire schedule add disk --cron \"30 3 * * *\" --command \
                 \"~/bin/cleanup.sh\"\n  ompwire schedule list\n  ompwire schedule run morning",
        opts: SCHEDULE_OPTS,
        pos: &[
            Pos {
                name: "action",
                help: "",
                choices: ACTION_CHOICES,
                default: "list",
                optional: true,
            },
            Pos {
                name: "name",
                help: "schedule name",
                choices: &[],
                default: "",
                optional: true,
            },
        ],
        subs: &[],
    },
    Spec {
        name: "gateway",
        help: "start, update, remove, list and control gateway bots",
        description: GATEWAY_DESCRIPTION,
        epilog: "examples:\n  ompwire gateway start\n  ompwire gateway start --platform \
                 telegram --name work\n  ompwire gateway start work --token-stdin < token.txt \
                 --yes\n  ompwire gateway start --platform whatsapp --allowed 6281234567890\n  \
                 ompwire gateway update work\n  ompwire gateway update work --thinking high \
                 --reasoning on --verbose off\n  ompwire gateway update work --groups \
                 -1001234,-1005678:all --group-mode mention\n  ompwire gateway update work \
                 --model inherit\n  ompwire gateway remove\n  ompwire gateway remove work --yes \
                 --purge\n  ompwire gateway list",
        opts: GATEWAY_OPTS,
        pos: &[
            Pos {
                name: "action",
                help: "start, update, remove, list, status, stop, restart, logs, types",
                choices: GATEWAY_ACTIONS,
                default: "",
                optional: true,
            },
            Pos {
                name: "name",
                help: "gateway name",
                choices: &[],
                default: "",
                optional: true,
            },
        ],
        subs: &[],
    },
    Spec {
        name: "status",
        help: "what this installation is set to, and whether it is running",
        description: "One screen: version and how it was installed, agent, \
                      model/mode/thinking, approvals, cwd, allowed users, token, mcp, gateway \
                      state, sessions, log.",
        epilog: "examples:\n  ompwire status",
        opts: &[],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "restart",
        help: "restart a running gateway so new code is used",
        description: "Restarts the systemd user unit when it is active, otherwise respawns the \
                      transport process it finds.",
        epilog: "examples:\n  ompwire restart",
        opts: &[],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "scrub-logs",
        help: "replace bot tokens already written to a log file",
        description: "New log lines are redacted as they are written; this cleans files written \
                      before that filter existed.",
        epilog: "examples:\n  ompwire scrub-logs\n  ompwire scrub-logs --file \
                 /tmp/ompwire-serve.log",
        opts: &[Opt::value(
            "file",
            "file",
            "log file to clean (default: logging.file from config)",
        )],
        pos: &[],
        subs: &[],
    },
    Spec {
        name: "version",
        help: "print the installed version and installer",
        description: "Shows the version of the running code, its commit, and which installer \
                      owns it.",
        epilog: "examples:\n  ompwire version",
        opts: &[],
        pos: &[],
        subs: &[],
    },
];

const TOP_OPTS: &[Opt] = &[
    Opt::flag(
        "version",
        "version",
        "show program's version number and exit",
    )
    .short('V'),
    Opt::value("config", "config", "path to config.toml"),
];

const TOP_POS: &[Pos] = &[Pos {
    name: "command",
    help: "",
    choices: &[],
    default: "",
    optional: true,
}];

/// The parser itself: no command, only its `--config` and its command list.
static TOP_SPEC: Spec = Spec {
    name: "",
    help: "",
    description: "Chat harness driving an OMP agent over its RPC mode",
    epilog: TOP_EPILOG,
    opts: TOP_OPTS,
    pos: TOP_POS,
    subs: COMMANDS,
};

fn top_spec() -> &'static Spec {
    &TOP_SPEC
}

// ---------------------------------------------------------------------------------- rendering

/// argparse's `-h` line, on every command.
const HELP_FLAG: Opt = Opt {
    id: "help",
    short: Some('h'),
    long: "help",
    metavar: "",
    help: "show this help message and exit",
    choices: &[],
    value: false,
    default: "",
};

fn options(opts: &'static [Opt]) -> Vec<&'static Opt> {
    let mut all = vec![&HELP_FLAG];
    all.extend(opts.iter());
    all
}

/// `min(COLUMNS, 80) - 2`, as argparse's HelpFormatter reads it.
fn width() -> usize {
    let columns = std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(80);
    columns.saturating_sub(2).max(11)
}

fn max_help_position(width: usize) -> usize {
    24.min(width.saturating_sub(20).max(4))
}

fn prog(spec: &Spec) -> String {
    if spec.name.is_empty() {
        "ompwire".to_string()
    } else {
        format!("ompwire {}", spec.name)
    }
}

/// clap wants a `&'static str` value name; every metavar this parser uses is a literal or a
/// choice list, so the small set is spelled out.
fn metavar_static(opt: &'static Opt) -> &'static str {
    if !opt.metavar.is_empty() {
        return opt.metavar;
    }
    match opt.choices {
        [] => METAVARS
            .iter()
            .find(|(id, _)| *id == opt.id)
            .map(|(_, metavar)| *metavar)
            .unwrap_or("VALUE"),
        ["ask", "write", "yolo"] => "{ask,write,yolo}",
        ["", "mention", "all", "read"] => "{,mention,all,read}",
        ["", "write", "yolo", "inherit"] => "{,write,yolo,inherit}",
        [
            "",
            "off",
            "auto",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "inherit",
        ] => "{,off,auto,minimal,low,medium,high,xhigh,inherit}",
        ["", "on", "off", "inherit"] => "{,on,off,inherit}",
        _ => "VALUE",
    }
}

/// The value name of every option that takes one, as argparse derives it from the dest.
///
/// Options whose name has no entry here (`thinking`, `reasoning`, `verbose`, `file`) derive
/// `DEST` the same way, so the table only holds the ones with a different spelling or a
/// multi-word dest.
const METAVARS: [(&str, &str); 19] = [
    ("config", "CONFIG"),
    ("query", "QUERY"),
    ("cwd", "CWD"),
    ("key", "KEY"),
    ("cron", "CRON"),
    ("on_calendar", "ON_CALENDAR"),
    ("prompt", "PROMPT"),
    ("command", "SHELL_COMMAND"),
    ("gateway", "GATEWAY"),
    ("timezone", "TIMEZONE"),
    ("timeout", "TIMEOUT"),
    ("name_flag", "NAME"),
    ("platform", "PLATFORM"),
    ("allowed", "ALLOWED"),
    ("groups", "GROUPS"),
    ("pair_phone", "PAIR_PHONE"),
    ("token", "TOKEN"),
    ("model", "MODEL"),
    ("file", "FILE"),
];

/// argparse's metavar for one option: explicit, else `{a,b}` for a choice, else `DEST`.
fn opt_metavar(opt: &'static Opt) -> String {
    metavar_static(opt).to_string()
}

fn opt_names(opt: &'static Opt) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(short) = opt.short {
        names.push(format!("-{short}"));
    }
    names.push(format!("--{}", opt.long));
    names
}

/// The left-hand column of one option in the help: `-q QUERY, --query QUERY`.
fn opt_invocation(opt: &'static Opt) -> String {
    let metavar = opt_metavar(opt);
    opt_names(opt)
        .iter()
        .map(|name| {
            if opt.value {
                format!("{name} {metavar}")
            } else {
                name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One option as the usage line spells it: `[-h]`, `[-q QUERY]`, `[--approval {ask,write,yolo}]`.
fn opt_usage(opt: &'static Opt) -> String {
    let first = if let Some(short) = opt.short {
        format!("-{short}")
    } else {
        format!("--{}", opt.long)
    };
    if opt.value {
        format!("[{first} {}]", opt_metavar(opt))
    } else {
        format!("[{first}]")
    }
}

fn pos_usage(pos: &Pos, is_command_list: bool) -> String {
    if is_command_list {
        return format!("{} ...", pos.name);
    }
    if pos.optional {
        format!("[{}]", pos.name)
    } else {
        pos.name.to_string()
    }
}

fn is_command_list(spec: &Spec) -> bool {
    !spec.subs.is_empty()
}

/// Python's `get_lines` inside `_format_usage`: pack parts up to `text_width`.
fn usage_lines(
    parts: &[String],
    indent: &str,
    prefix: Option<&str>,
    text_width: usize,
) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line: Vec<String> = Vec::new();
    let mut line_len = match prefix {
        Some(prefix) => prefix.len(),
        None => indent.len(),
    }
    .saturating_sub(1);
    for part in parts {
        if line_len + 1 + part.chars().count() > text_width && !line.is_empty() {
            lines.push(format!("{indent}{}", line.join(" ")));
            line.clear();
            line_len = indent.len().saturating_sub(1);
        }
        line.push(part.clone());
        line_len += 1 + part.chars().count();
    }
    if !line.is_empty() {
        lines.push(format!("{indent}{}", line.join(" ")));
    }
    if prefix.is_some()
        && let Some(first) = lines.first_mut()
    {
        *first = first.strip_prefix(indent).unwrap_or(first).to_string();
    }
    lines
}

/// `usage: ...`, wrapped the way argparse wraps it.
fn usage_block(spec: &Spec, text_width: usize) -> String {
    let prefix = "usage: ";
    let name = prog(spec);
    let opts: Vec<String> = options(spec.opts)
        .iter()
        .map(|opt| opt_usage(opt))
        .collect();
    let pos: Vec<String> = spec
        .pos
        .iter()
        .map(|pos| pos_usage(pos, is_command_list(spec) && pos.name == "command"))
        .collect();
    let flat = std::iter::once(name.clone())
        .chain(opts.iter().cloned())
        .chain(pos.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");
    if prefix.len() + flat.chars().count() <= text_width {
        return format!("{prefix}{flat}");
    }
    let lines = if prefix.len() + name.chars().count() <= (text_width * 3) / 4 {
        let indent = " ".repeat(prefix.len() + name.chars().count() + 1);
        let mut parts = vec![name.clone()];
        parts.extend(opts.iter().cloned());
        let mut lines = usage_lines(&parts, &indent, Some(prefix), text_width);
        lines.extend(usage_lines(&pos, &indent, None, text_width));
        lines
    } else {
        let indent = " ".repeat(prefix.len());
        let mut parts = opts.clone();
        parts.extend(pos.iter().cloned());
        let mut lines = usage_lines(&parts, &indent, None, text_width);
        if lines.len() > 1 {
            lines = usage_lines(&opts, &indent, None, text_width);
            lines.extend(usage_lines(&pos, &indent, None, text_width));
        }
        if let Some(first) = lines.first_mut() {
            *first = format!("{name} {first}");
        }
        lines
    };
    format!("{prefix}{}", lines.join("\n"))
}

/// Python's `textwrap.wrap` as argparse uses it: greedy fill, a separator is its own chunk, and a
/// hyphen is a break opportunity (`--token-stdin` splits after the hyphen at a narrow width).
fn wrap(text: &str, at: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    for (index, word) in text.split_whitespace().enumerate() {
        if index > 0 {
            chunks.push(" ".to_string());
        }
        let mut start = 0;
        for (position, character) in word.char_indices() {
            if character == '-' && position + 1 > start {
                chunks.push(word[start..=position].to_string());
                start = position + 1;
            }
        }
        if start < word.len() {
            chunks.push(word[start..].to_string());
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut index = 0;
    while index < chunks.len() {
        let mut line = String::new();
        while index < chunks.len() {
            let chunk = &chunks[index];
            if line.is_empty() && !lines.is_empty() && chunk.trim().is_empty() {
                index += 1;
                continue;
            }
            if line.chars().count() + chunk.chars().count() <= at {
                line.push_str(chunk);
                index += 1;
            } else if line.is_empty() {
                // a chunk wider than the column: argparse breaks long words, and this one ends
                line.push_str(chunk);
                index += 1;
            } else {
                break;
            }
        }
        let trimmed = line.trim_end().to_string();
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// One action of a help section, padded and wrapped like argparse's `_format_action`.
fn action_block(
    indent: usize,
    invocation: &str,
    help: &str,
    help_position: usize,
    width: usize,
) -> String {
    let help_width = width.saturating_sub(help_position).max(11);
    let action_width = help_position.saturating_sub(indent + 2);
    let invoked = invocation.chars().count();
    if help.is_empty() {
        return format!("{}{invocation}\n", " ".repeat(indent));
    }
    let (head, first_indent) = if invoked <= action_width {
        (
            format!("{}{invocation:<action_width$}  ", " ".repeat(indent)),
            0,
        )
    } else {
        (
            format!("{}{invocation}\n", " ".repeat(indent)),
            help_position,
        )
    };
    let lines = wrap(help, help_width);
    let mut out = head;
    out.push_str(&format!("{}{}\n", " ".repeat(first_indent), lines[0]));
    for line in &lines[1..] {
        out.push_str(&format!("{}{}\n", " ".repeat(help_position), line));
    }
    out
}

/// The whole help text of one command.
fn render_help(spec: &Spec) -> String {
    render_help_at(spec, width())
}

/// The same at an explicit width: 78 is a terminal 80 columns wide, which is what argparse sees.
fn render_help_at(spec: &Spec, width: usize) -> String {
    let mut longest = 0;
    for opt in options(spec.opts) {
        longest = longest.max(2 + opt_invocation(opt).chars().count());
    }
    for pos in spec.pos {
        longest = longest.max(2 + pos.name.chars().count());
    }
    let help_position = (longest + 2).min(max_help_position(width));

    let mut blocks: Vec<String> = vec![usage_block(spec, width)];
    if !spec.description.is_empty() {
        blocks.push(spec.description.to_string());
    }
    if !spec.pos.is_empty() {
        let mut block = String::from("positional arguments:\n");
        for pos in spec.pos {
            block.push_str(&action_block(2, pos.name, pos.help, help_position, width));
        }
        blocks.push(block.trim_end().to_string());
    }
    let mut block = String::from("options:\n");
    for opt in options(spec.opts) {
        block.push_str(&action_block(
            2,
            &opt_invocation(opt),
            opt.help,
            help_position,
            width,
        ));
    }
    blocks.push(block.trim_end().to_string());
    if is_command_list(spec) {
        // argparse lists a subparser's choices as indented pseudo-actions under the positional
        let mut listing = Vec::new();
        for sub in spec.subs {
            listing.push(action_block(4, sub.name, sub.help, help_position, width));
        }
        if let Some(first) = blocks
            .iter_mut()
            .find(|b| b.starts_with("positional arguments:"))
        {
            *first = format!("{first}\n{}", listing.concat().trim_end());
        }
    }
    if !spec.epilog.is_empty() {
        blocks.push(spec.epilog.to_string());
    }
    format!("{}\n", blocks.join("\n\n").trim_end_matches('\n'))
}

/// No arguments is a question about this tool, not a request for a chat.
fn no_command_text() -> String {
    format!("{}{NO_COMMAND_HINT}", render_help(top_spec()))
}

/// The help text of one command, for callers that print it themselves (`gateway` with no action).
pub fn help_for(name: &str) -> String {
    match find_spec(name) {
        Some(spec) => render_help(spec),
        None => render_help(top_spec()),
    }
}

// ------------------------------------------------------------------------------------ parsing

fn clap_for(spec: &'static Spec) -> Clap {
    // clap keys subcommands by name; the program name it prints is ours to render
    let mut command = Clap::new(if spec.name.is_empty() {
        "ompwire"
    } else {
        spec.name
    })
    .disable_help_flag(true)
    .disable_version_flag(true)
    .disable_help_subcommand(true)
    .infer_long_args(true);
    for opt in options(spec.opts) {
        let mut arg = Arg::new(opt.id).long(opt.long).help(opt.help);
        if let Some(short) = opt.short {
            arg = arg.short(short);
        }
        if opt.value {
            arg = arg.value_name(metavar_static(opt));
            if !opt.choices.is_empty() {
                arg = arg.value_parser(clap::builder::PossibleValuesParser::new(opt.choices));
            }
            if !opt.default.is_empty() {
                arg = arg.default_value(opt.default);
            }
        } else {
            arg = arg.action(ArgAction::SetTrue);
        }
        command = command.arg(arg);
    }
    // the command list is the positional of the top-level parser: clap takes the subcommands
    if !is_command_list(spec) {
        for (index, pos) in spec.pos.iter().enumerate() {
            let mut arg = Arg::new(pos.name)
                .index(index + 1)
                .required(!pos.optional)
                .value_name(pos.name)
                .help(pos.help);
            if !pos.choices.is_empty() {
                arg = arg.value_parser(clap::builder::PossibleValuesParser::new(pos.choices));
            }
            if !pos.default.is_empty() {
                arg = arg.default_value(pos.default);
            }
            command = command.arg(arg);
        }
    }
    for sub in spec.subs {
        command = command.subcommand(clap_for(sub));
    }
    command
}

/// `--groups -1001,-1002:all` → `--groups=-1001,-1002:all`: a Telegram group id is negative and
/// a parser takes a value starting with `-` for a flag unless it is spelled with `=`.
pub(crate) fn join_negative_ids(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut index = 0;
    while index < argv.len() {
        if argv[index] == "--groups"
            && index + 1 < argv.len()
            && argv[index + 1].starts_with('-')
            && argv[index + 1]
                .chars()
                .nth(1)
                .is_some_and(|c| c.is_ascii_digit())
        {
            out.push(format!("--groups={}", argv[index + 1]));
            index += 2;
            continue;
        }
        out.push(argv[index].clone());
        index += 1;
    }
    out
}

fn find_spec(name: &str) -> Option<&'static Spec> {
    COMMANDS.iter().find(|spec| spec.name == name)
}

/// The argparse error line: usage, then `prog: error: …`, on stderr, exit 2.
fn argument_error(spec: &Spec, message: &str) -> i32 {
    eprintln!("{}", usage_block(spec, width()));
    eprintln!("{}: error: {message}", prog(spec));
    2
}

/// The argument name clap reports, as the spec spells it: clap wraps a positional's value name
/// in brackets and prefixes an option's with dashes.
fn arg_name(raw: &str) -> String {
    raw.split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_start_matches('-')
        .trim_matches(|character| character == '[' || character == ']')
        .to_string()
}

/// The command an error belongs to: the usage line under it must be that command's.
fn error_owner(top: &'static Spec, name: &str) -> Option<&'static Spec> {
    let owns = |spec: &Spec| {
        spec.opts
            .iter()
            .any(|opt| opt.id == name || opt.long == name)
            || spec.pos.iter().any(|pos| pos.name == name)
    };
    if owns(top) {
        return Some(top);
    }
    COMMANDS.iter().find(|spec| owns(spec))
}

/// The argparse error line: usage of the command that owns the argument, then `prog: error: …`.
fn clap_error(top: &'static Spec, err: &clap::Error) -> i32 {
    use clap::error::{ContextKind, ContextValue, ErrorKind};

    let context = |kind: ContextKind| -> String {
        match err.get(kind) {
            Some(ContextValue::String(text)) => text.clone(),
            Some(ContextValue::Strings(list)) => list.join(" "),
            _ => String::new(),
        }
    };
    let raw = context(ContextKind::InvalidArg);
    let name = arg_name(&raw);
    let spec = error_owner(top, &name).unwrap_or(top);
    // an option is named with its long form, a positional by its bare name
    let label = match spec
        .opts
        .iter()
        .find(|opt| opt.id == name || opt.long == name)
    {
        Some(opt) => format!("--{}", opt.long),
        None => name.clone(),
    };
    let message = match err.kind() {
        ErrorKind::InvalidSubcommand => {
            let value = context(ContextKind::InvalidSubcommand);
            let listed: Vec<String> = COMMANDS
                .iter()
                .map(|command| format!("'{}'", command.name))
                .collect();
            format!(
                "argument command: invalid choice: '{value}' (choose from {})",
                listed.join(", ")
            )
        }
        ErrorKind::UnknownArgument => {
            if raw.is_empty() {
                err.to_string().trim().to_string()
            } else {
                format!("unrecognized arguments: {raw}")
            }
        }
        ErrorKind::InvalidValue => {
            let value = context(ContextKind::InvalidValue);
            let choices = spec
                .pos
                .iter()
                .find(|pos| pos.name == name)
                .map(|pos| pos.choices)
                .or_else(|| {
                    spec.opts
                        .iter()
                        .find(|opt| opt.id == name || opt.long == name)
                        .map(|opt| opt.choices)
                })
                .unwrap_or(&[]);
            if value.is_empty() {
                format!("argument {label}: expected one argument")
            } else if choices.is_empty() {
                format!("argument {label}: {value}")
            } else {
                let listed: Vec<String> =
                    choices.iter().map(|choice| format!("'{choice}'")).collect();
                format!(
                    "argument {label}: invalid choice: '{value}' (choose from {})",
                    listed.join(", ")
                )
            }
        }
        _ => err.to_string().trim().to_string(),
    };
    argument_error(spec, &message)
}

/// Python's `%g` for the numbers a schedule holds: 1800.0 is "1800", 0.5 stays "0.5".
fn g(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

/// The version banner argparse's `action="version"` prints.
pub fn version_text() -> String {
    format!("ompwire {}", crate::VERSION)
}

/// Everything the top-level parse can produce.
enum Command {
    Help {
        topic: String,
    },
    Chat {
        query: String,
        cwd: String,
        key: String,
    },
    Doctor,
    Sessions,
    Config,
    Update {
        edge: bool,
        check: bool,
        force: bool,
        restart: bool,
    },
    Setup {
        yes: bool,
        force: bool,
        install_omp: bool,
    },
    Uninstall {
        yes: bool,
        dry_run: bool,
        keep_config: bool,
        force: bool,
    },
    Schedule(Box<ScheduleArgs>),
    Gateway(Box<GatewayArgs>),
    Status,
    Restart,
    ScrubLogs {
        file: String,
    },
    Version,
}

#[derive(Clone, Default)]
pub struct ScheduleArgs {
    pub action: String,
    pub name: String,
    cron: String,
    on_calendar: String,
    prompt: String,
    command: String,
    gateway: String,
    timezone: String,
    keep_session: bool,
    pub approval: String,
    timeout: f64,
    pub no_start: bool,
}

#[derive(Clone, Default)]
pub struct GatewayArgs {
    pub action: String,
    pub name: String,
    pub name_flag: String,
    pub platform: String,
    pub allowed: String,
    pub groups: Option<String>,
    pub group_mode: String,
    pub relink: bool,
    pub pair_phone: String,
    pub token: String,
    pub token_stdin: bool,
    pub model: String,
    pub cwd: String,
    pub approval: String,
    pub thinking: String,
    pub reasoning: String,
    pub verbose: String,
    pub purge: bool,
    pub no_start: bool,
    pub force: bool,
    pub yes: bool,
}

fn text(matches: &clap::ArgMatches, id: &str) -> String {
    matches.get_one::<String>(id).cloned().unwrap_or_default()
}

fn flag(matches: &clap::ArgMatches, id: &str) -> bool {
    matches.get_flag(id)
}

fn schedule_args(matches: &clap::ArgMatches) -> ScheduleArgs {
    ScheduleArgs {
        action: text(matches, "action"),
        name: text(matches, "name"),
        cron: text(matches, "cron"),
        on_calendar: text(matches, "on_calendar"),
        prompt: text(matches, "prompt"),
        command: text(matches, "command"),
        gateway: text(matches, "gateway"),
        timezone: text(matches, "timezone"),
        keep_session: flag(matches, "keep_session"),
        approval: text(matches, "approval"),
        timeout: text(matches, "timeout").trim().parse().unwrap_or(1800.0),
        no_start: flag(matches, "no_start"),
    }
}

fn gateway_args(matches: &clap::ArgMatches) -> GatewayArgs {
    GatewayArgs {
        action: text(matches, "action"),
        name: text(matches, "name"),
        name_flag: text(matches, "name_flag"),
        platform: text(matches, "platform"),
        allowed: text(matches, "allowed"),
        groups: matches.get_one::<String>("groups").cloned(),
        group_mode: text(matches, "group_mode"),
        relink: flag(matches, "relink"),
        pair_phone: text(matches, "pair_phone"),
        token: text(matches, "token"),
        token_stdin: flag(matches, "token_stdin"),
        model: text(matches, "model"),
        cwd: text(matches, "cwd"),
        approval: text(matches, "approval"),
        thinking: text(matches, "thinking"),
        reasoning: text(matches, "reasoning"),
        verbose: text(matches, "verbose"),
        purge: flag(matches, "purge"),
        no_start: flag(matches, "no_start"),
        force: flag(matches, "force"),
        yes: flag(matches, "yes"),
    }
}

/// What the command line asked for, or the text (or code) that ends the run before any command.
enum Outcome {
    Run {
        command: Command,
        config: Option<PathBuf>,
    },
    Print(String),
    Exit(i32),
}

fn parse(argv: &[String]) -> Outcome {
    let top = top_spec();
    let mut full = vec!["ompwire".to_string()];
    full.extend(join_negative_ids(argv));
    let mut matches = match clap_for(top).try_get_matches_from(full) {
        Ok(matches) => matches,
        Err(err) => return Outcome::Exit(clap_error(top, &err)),
    };
    let config = matches.remove_one::<String>("config").map(PathBuf::from);
    if flag(&matches, "help") {
        return Outcome::Print(render_help(top));
    }
    if flag(&matches, "version") {
        return Outcome::Print(version_text());
    }
    let Some((name, sub)) = matches.remove_subcommand() else {
        return Outcome::Print(no_command_text());
    };
    let Some(spec) = find_spec(&name) else {
        return Outcome::Exit(argument_error(
            top,
            &format!("unrecognized arguments: {name}"),
        ));
    };
    if flag(&sub, "help") {
        return Outcome::Print(render_help(spec));
    }
    let command = match name.as_str() {
        "help" => Command::Help {
            topic: text(&sub, "topic"),
        },
        "chat" => Command::Chat {
            query: text(&sub, "query"),
            cwd: text(&sub, "cwd"),
            key: text(&sub, "key"),
        },
        "doctor" => Command::Doctor,
        "sessions" => Command::Sessions,
        "config" => Command::Config,
        "update" => Command::Update {
            edge: flag(&sub, "edge"),
            check: flag(&sub, "check"),
            force: flag(&sub, "force"),
            restart: !flag(&sub, "no_restart"),
        },
        "setup" => Command::Setup {
            yes: flag(&sub, "yes"),
            force: flag(&sub, "force"),
            install_omp: flag(&sub, "install_omp"),
        },
        "uninstall" => Command::Uninstall {
            yes: flag(&sub, "yes"),
            dry_run: flag(&sub, "dry_run"),
            keep_config: flag(&sub, "keep_config"),
            force: flag(&sub, "force"),
        },
        "schedule" => Command::Schedule(Box::new(schedule_args(&sub))),
        "gateway" => Command::Gateway(Box::new(gateway_args(&sub))),
        "status" => Command::Status,
        "restart" => Command::Restart,
        "scrub-logs" => Command::ScrubLogs {
            file: text(&sub, "file"),
        },
        "version" => Command::Version,
        other => {
            return Outcome::Exit(argument_error(
                top,
                &format!("unrecognized arguments: {other}"),
            ));
        }
    };
    Outcome::Run { command, config }
}

// ----------------------------------------------------------------------------------- commands

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or(0.0)
}

fn chat_key() -> String {
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    format!("cli:{cwd}")
}

fn cmd_chat(config: Option<&Path>, query: &str, cwd: &str, key: &str) -> i32 {
    let config = match config::load_config(config) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    for warning in &config.warnings {
        eprintln!("warn: {warning}");
    }
    // state moved out of ~/.local/state; an install that upgrades keeps its sessions
    for line in config::migrate_state_dir(None) {
        eprintln!("migrated {line}");
    }
    // `ompwire chat` used the shared store; its rows are copied to its own the first time
    for line in gateways::migrate("") {
        eprintln!("migrated {line}");
    }
    let key = if key.is_empty() {
        chat_key()
    } else {
        key.to_string()
    };
    crate::chat::run_chat(
        config,
        &key,
        if query.is_empty() { None } else { Some(query) },
        if cwd.is_empty() { None } else { Some(cwd) },
    )
}

fn cmd_sessions(config: Option<&Path>) -> i32 {
    let config = match config::load_config(config) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    let mut printed = 0;
    for (owner, path) in gateways::stores(Some(&config)).unwrap_or_default() {
        if !path.is_file() {
            continue;
        }
        let store = match crate::store::SessionStore::open(&path) {
            Ok(store) => store,
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        let rows = store.all().unwrap_or_default();
        for row in rows {
            let age = (now_epoch() - row.updated_at) as i64;
            let id: String = row.session_id.chars().take(8).collect();
            println!("{id}  {age:>7}s ago  {}  [{owner} {}]", row.cwd, row.key);
            printed += 1;
        }
        let _ = store.close();
    }
    if printed == 0 {
        println!("no sessions recorded");
    }
    0
}

/// Python's `repr()` for the values a config holds.
fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(_) => config::value_text(value),
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(python_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{}: {}",
                    python_repr(&Value::String(key.clone())),
                    python_repr(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn cmd_config(config: Option<&Path>) -> i32 {
    let config = match config::load_config(config) {
        Ok(config) => config,
        Err(exc) => {
            eprintln!("FAIL {exc}");
            return 1;
        }
    };
    match &config.path {
        Some(path) => println!("config file: {}", path.display()),
        None => println!("config file: (none — defaults + env)"),
    }
    for candidate in config::config_search_paths() {
        println!("  search path: {candidate}");
    }
    for (section, values) in &config.data {
        let Value::Object(values) = values else {
            continue;
        };
        println!("\n[{section}]");
        for (key, value) in values {
            let redacted = ["token", "api_key", "password", "secret"]
                .iter()
                .any(|needle| key.contains(needle));
            let shown = if redacted && config::truthy(value) {
                "***".to_string()
            } else {
                python_repr(value)
            };
            println!("  {key} = {shown}");
        }
    }
    0
}

fn cmd_schedule(args: ScheduleArgs) -> i32 {
    use crate::schedules::{self, AddOptions};

    let action = if args.action.is_empty() {
        "list"
    } else {
        args.action.as_str()
    };

    if action == "_run" {
        // called by the systemd unit, not by a person
        return crate::schedule_run::main(&args.name);
    }

    if action == "list" {
        let items = match schedules::load() {
            Ok(items) => items,
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        if items.is_empty() {
            println!(
                "no schedule configured. Run `ompwire schedule add <name> --cron \"0 7 * * *\" \
                 --prompt ...` (an agent turn) or `--command ...` (a shell command, no agent)."
            );
            return 0;
        }
        let width = items
            .keys()
            .map(|name| name.chars().count())
            .max()
            .unwrap_or(0);
        for (name, item) in &items {
            let state = schedules::next_elapse(name);
            let state = if state.is_empty() {
                "-".to_string()
            } else {
                state
            };
            let last = if item.last_status.is_empty() {
                "never run"
            } else {
                item.last_status.as_str()
            };
            println!(
                "{name:<width$}  {:<34} {:<13} -> {:<12} next {state:<22} {last}",
                schedules::describe(item),
                item.timezone,
                item.gateway
            );
        }
        return 0;
    }

    if action == "add" {
        let options = AddOptions {
            name: &args.name,
            cron: &args.cron,
            prompt: &args.prompt,
            gateway: &args.gateway,
            ephemeral: !args.keep_session,
            approval: &args.approval,
            timeout: args.timeout,
            calendar: &args.on_calendar,
            timezone: &args.timezone,
            command: &args.command,
        };
        let item = match schedules::add(&options) {
            Ok(item) => item,
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        if !args.no_start
            && let Err(exc) = schedules::install(&item).and_then(|_| schedules::enable(&item.name))
        {
            eprintln!("FAIL {exc}");
            return 1;
        }
        println!(
            "ok   schedule {}: {} -> gateway {}",
            item.name,
            item.on_calendar(),
            item.gateway
        );
        if !args.no_start {
            println!("     units: {}", schedules::unit_names(&item.name).1);
            let next = schedules::next_elapse(&item.name);
            println!(
                "     next:  {}",
                if next.is_empty() {
                    "see systemctl --user list-timers".to_string()
                } else {
                    next
                }
            );
        }
        return 0;
    }

    if action == "remove" || action == "rm" {
        let item = match schedules::get(&args.name) {
            Ok(item) => {
                schedules::uninstall(&item.name);
                match schedules::remove(&item.name) {
                    Ok(removed) => removed,
                    Err(exc) => {
                        eprintln!("FAIL {exc}");
                        return 1;
                    }
                }
            }
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        println!("ok   removed schedule {} and its timer", item.name);
        return 0;
    }

    if action == "run" {
        let what = match schedules::get(&args.name) {
            Ok(item) if item.command.is_empty() => "one turn",
            Ok(_) => "one command",
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        println!(
            "running schedule {} now (this runs {what} in the foreground)",
            args.name
        );
        return crate::schedule_run::main(&args.name);
    }

    if action == "show" {
        let item = match schedules::get(&args.name) {
            Ok(item) => item,
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        };
        println!("name      {}", item.name);
        println!(
            "cron      {}",
            if item.cron.is_empty() {
                "-"
            } else {
                &item.cron
            }
        );
        println!("calendar  {}", item.on_calendar());
        println!("gateway   {}", item.gateway);
        if !item.command.is_empty() {
            println!("command   {}", item.command);
            println!("agent     none (output is sent as printed; no output, no message)");
        } else {
            println!("prompt    {}", item.prompt);
            println!(
                "session   {}",
                if item.ephemeral {
                    "ephemeral"
                } else {
                    "persisted"
                }
            );
            println!("approval  {} (unattended)", item.approval);
        }
        println!("timeout   {}s", g(item.timeout));
        println!(
            "last      {}",
            if item.last_status.is_empty() {
                "never run"
            } else {
                &item.last_status
            }
        );
        let next = schedules::next_elapse(&item.name);
        println!("next      {}", if next.is_empty() { "-" } else { &next });
        return 0;
    }

    eprintln!("FAIL unknown action {action}");
    1
}

/// Which units would start the gateway and then lose the agent.
///
/// A unit carries the PATH of the shell that generated it. When an agent lives in `~/.local/bin`
/// and the unit was written before that PATH was recorded, the poller starts, connects, and every
/// turn fails with "agent command not found". The unit on disk is compared against what this
/// version would write, so a stale unit is named here instead of being discovered in the chat.
fn doctor_units(agent: &str) {
    let directory = which::which(agent)
        .ok()
        .map(|path| path.display().to_string())
        .and_then(|path| {
            std::path::Path::new(&path)
                .parent()
                .map(|parent| parent.display().to_string())
        })
        .unwrap_or_else(|| ".".to_string());
    let mut units: Vec<PathBuf> = std::fs::read_dir(crate::paths::unit_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy())
                .is_some_and(|name| name.starts_with("ompwire-") && name.ends_with(".service"))
        })
        .collect();
    units.sort();
    let mut stale: Vec<(String, String)> = Vec::new();
    for unit in units {
        let name = unit
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = std::fs::read_to_string(&unit).unwrap_or_default();
        stale.push((name, text));
    }
    for line in unit_warnings(&stale, &directory) {
        println!("{line}");
    }
}

/// What doctor says about the units it found: one line each for a unit that predates `PATH` in its
/// unit file or that cannot see the agent's directory.
fn unit_warnings(units: &[(String, String)], directory: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for (name, text) in units {
        let Some(rest) = text.split_once("Environment=PATH=").map(|(_, rest)| rest) else {
            let gateway = name
                .trim_start_matches("ompwire-")
                .trim_end_matches(".service");
            lines.push(format!(
                "--   {name} predates PATH in its unit: `ompwire gateway restart {gateway}`"
            ));
            continue;
        };
        let line = rest.lines().next().unwrap_or_default();
        if !directory.is_empty() && !format!(":{line}:").contains(&format!(":{directory}:")) {
            lines.push(format!(
                "--   {name} does not have {directory} on its PATH: restart the gateway to \
                 rewrite it"
            ));
        }
    }
    lines
}

/// What doctor asks the machine, as a seam: a test answers without a subprocess or the network.
pub trait Machine {
    fn agent_path(&self, command: &str) -> Option<String>;
    fn handshake(&self, command: &str, config: &Config) -> Result<Handshake, String>;
    fn bot_identity(&self, token: &str) -> String;
    fn mcp_servers(&self) -> Vec<String>;
}

/// The one handshake doctor makes: what the agent says about itself.
pub struct Handshake {
    pub session: String,
    pub provider: String,
    pub model: String,
    pub thinking: String,
    pub models: usize,
    pub levels: Vec<String>,
}

pub struct ThisMachine;

impl Machine for ThisMachine {
    fn agent_path(&self, command: &str) -> Option<String> {
        crate::setup::agent_path(command)
    }

    fn handshake(&self, command: &str, config: &Config) -> Result<Handshake, String> {
        let cwd = config.str("agent", "cwd", "");
        let cwd = if cwd.is_empty() {
            crate::paths::home()
        } else {
            crate::paths::expand(&cwd)
        };
        let client = crate::rpc::AgentClient::new(crate::rpc::ClientOptions {
            command: command.to_string(),
            args: {
                let mut args = crate::engine::agent_args(config);
                args.push("--no-session".to_string());
                args
            },
            cwd: Some(cwd),
            env: None,
            startup_timeout: std::time::Duration::from_secs_f64(config.f64(
                "acp",
                "startup_timeout",
                60.0,
            )),
        });
        let runtime = tokio::runtime::Runtime::new().map_err(|exc| exc.to_string())?;
        runtime.block_on(async {
            let answer = async {
                let state = client.state().await?;
                let model = state.get("model").cloned().unwrap_or(Value::Null);
                let provider = model
                    .get("provider")
                    .map(config::value_text)
                    .unwrap_or_default();
                let id = model.get("id").map(config::value_text).unwrap_or_default();
                let thinking = state
                    .get("thinkingLevel")
                    .map(config::value_text)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "-".to_string());
                let session = state
                    .get("sessionId")
                    .map(config::value_text)
                    .unwrap_or_default();
                let models = client.models().await.map(|rows| rows.len()).unwrap_or(0);
                let levels = client.thinking_levels().await.unwrap_or_default();
                Ok::<Handshake, crate::rpc::AgentError>(Handshake {
                    session,
                    provider,
                    model: id,
                    thinking,
                    models,
                    levels,
                })
            }
            .await;
            client.close().await;
            answer.map_err(|exc| exc.to_string())
        })
    }

    fn bot_identity(&self, token: &str) -> String {
        crate::setup::bot_identity(token, 10.0)
    }

    fn mcp_servers(&self) -> Vec<String> {
        crate::engine::mcp_server_names()
    }
}

fn cmd_doctor(config: Option<&Path>) -> i32 {
    doctor_with(config, &ThisMachine)
}

fn doctor_with(config_path: Option<&Path>, machine: &dyn Machine) -> i32 {
    let (code, text) = doctor_report(config_path, machine);
    print!("{text}");
    code
}

/// The lines doctor prints, and the exit code they add up to. A test reads them instead of a
/// terminal; the caller prints them unchanged.
fn doctor_report(config_path: Option<&Path>, machine: &dyn Machine) -> (i32, String) {
    let mut out: Vec<String> = Vec::new();
    macro_rules! line {
        ($($arg:tt)*) => {
            out.push(format!($($arg)*))
        };
    }
    let config = match config::load_config(config_path) {
        Ok(config) => config,
        Err(exc) => {
            line!("FAIL {exc}");
            return (1, format!("{}\n", out.join("\n")));
        }
    };
    let mut failures = 0;

    let command = config.str("acp", "command", "omp");
    let Some(path) = machine.agent_path(&command) else {
        line!("FAIL agent command not found on PATH: {command}");
        return (1, format!("{}\n", out.join("\n")));
    };
    line!("ok   agent command: {path}");
    // The config file is not the whole truth: /yolo and /approval are per chat and live in the
    // store, so a doctor that only reads the file reports a gate that is not there.
    let mut open_chats: Vec<String> = Vec::new();
    for (owner, store_file) in gateways::stores(Some(&config)).unwrap_or_default() {
        if !store_file.is_file() {
            continue;
        }
        match crate::store::SessionStore::open(&store_file) {
            Ok(probe) => {
                for (chat, prefs) in probe.all_prefs().unwrap_or_default() {
                    if matches!(
                        prefs
                            .get("yolo")
                            .map(|value| value.to_lowercase())
                            .as_deref(),
                        Some("1") | Some("true") | Some("on")
                    ) {
                        open_chats.push(format!("{owner} chat {chat} (yolo on)"));
                    }
                    if prefs.get("approval").map(String::as_str) == Some("allow") {
                        open_chats.push(format!("{owner} chat {chat} (approval allow)"));
                    }
                }
                let _ = probe.close();
            }
            Err(exc) => {
                line!(
                    "WARN could not read per-chat preferences in {}: {exc}",
                    store_file.display()
                );
            }
        }
    }
    let file_yolo = config.bool("agent", "yolo", false);
    if file_yolo || !open_chats.is_empty() {
        let detail = if open_chats.is_empty() {
            "yolo in the config file".to_string()
        } else {
            open_chats.join(", ")
        };
        line!("WARN no gate: {detail} · the agent can write and run anything inside its cwd");
    } else {
        line!(
            "ok   approvals: {} · a shell command asks in the chat",
            config.str("agent", "approval_mode", "write")
        );
    }
    doctor_units(&command);

    // the v0.14 single-gateway unit would start a second poller on one credential
    let legacy = crate::paths::unit_dir().join("ompwire.service");
    if legacy.is_file() {
        line!(
            "--   {} is the old single-gateway unit; delete it so only the per-gateway units run",
            legacy.display()
        );
    }

    for (owner, store_file) in gateways::stores(Some(&config)).unwrap_or_default() {
        if !store_file.is_file() {
            line!(
                "--   session store {owner}: none yet ({})",
                store_file.display()
            );
            continue;
        }
        match crate::store::SessionStore::open(&store_file) {
            Ok(probe) => {
                let _ = probe.close();
                line!(
                    "ok   session store writable: {owner} {}",
                    store_file.display()
                );
            }
            Err(exc) => {
                line!("FAIL session store {owner}: {exc}");
                failures += 1;
            }
        }
    }

    match machine.handshake(&command, &config) {
        Ok(handshake) => {
            let short: String = handshake.session.chars().take(8).collect();
            line!(
                "ok   RPC-UI handshake: session {short} · model {}/{} · thinking {}",
                handshake.provider,
                handshake.model,
                handshake.thinking
            );
            let levels = if handshake.levels.is_empty() {
                "-".to_string()
            } else {
                handshake.levels.join(", ")
            };
            line!(
                "     models available: {} · thinking levels: {levels}",
                handshake.models
            );
        }
        Err(exc) => {
            line!("FAIL RPC-UI handshake: {exc}");
            failures += 1;
        }
    }

    let servers = machine.mcp_servers();
    line!(
        "ok   mcp: omp loads {} from its own mcp.json",
        if servers.is_empty() {
            "none".to_string()
        } else {
            servers.join(", ")
        }
    );

    let items = match gateways::load() {
        Ok(items) => items,
        Err(exc) => {
            line!("FAIL gateways: {exc}");
            failures += 1;
            Vec::new()
        }
    };
    if items.is_empty() {
        line!("--   no gateway configured (run `ompwire gateway start`)");
    }
    for item in &items {
        if item.kind == "whatsapp" {
            let number = gateways::identity(item);
            if number.is_empty() {
                // a Python install's store is a different schema: the link cannot be carried over
                let legacy = crate::wa_client::legacy_session_path(&item.name);
                if legacy.is_file() {
                    line!(
                        "--   gateway {}: whatsapp.db is a Python install's link, which this \
                         version cannot read; relink with `ompwire gateway start {}`",
                        item.name,
                        item.name
                    );
                }
                line!(
                    "FAIL gateway {}: no linked WhatsApp device (`ompwire gateway start {}`)",
                    item.name,
                    item.name
                );
            } else {
                line!("ok   gateway {}: whatsapp {number}", item.name);
            }
        } else if gateways::token(item).is_empty() {
            line!(
                "FAIL gateway {}: no credential (`ompwire gateway start {}` or set {})",
                item.name,
                item.name,
                item.token_var()
            );
        } else {
            let username = machine.bot_identity(&gateways::token(item));
            if username.is_empty() {
                line!(
                    "--   gateway {}: Telegram rejected the credential (revoked or rotating; \
                     `ompwire gateway start {}`)",
                    item.name,
                    item.name
                );
            } else {
                line!("ok   gateway {}: @{username}", item.name);
            }
        }
        if item.allowed.is_empty() {
            line!(
                "--   allowed users for {}: none (nobody can talk to this bot)",
                item.name
            );
        } else {
            line!(
                "ok   allowed users for {}: {}",
                item.name,
                item.allowed.join(", ")
            );
        }
    }

    line!(
        "\n{} · ompwire {}",
        if failures > 0 { "FAILED" } else { "ready" },
        crate::VERSION
    );
    let code = if failures > 0 { 1 } else { 0 };
    (code, format!("{}\n", out.join("\n")))
}

fn cmd_version() -> i32 {
    let commit = crate::update::current_commit();
    if commit.is_empty() {
        println!("ompwire {}", crate::update::current_version());
    } else {
        println!("ompwire {} ({commit})", crate::update::current_version());
    }
    println!("installer: {}", crate::update::install_mode());
    0
}

fn cmd_help(topic: &str) -> i32 {
    if topic.is_empty() {
        print!("{}", render_help(top_spec()));
        return 0;
    }
    match find_spec(topic) {
        Some(spec) => {
            print!("{}", render_help(spec));
            0
        }
        None => {
            eprintln!("unknown command: {topic}\n");
            print!("{}", render_help(top_spec()));
            2
        }
    }
}

fn cmd_gateway(args: &GatewayArgs, config: Option<&Path>) -> i32 {
    crate::gateway_cli::run(args, config)
}

fn cmd_scrub(file: &str, config: Option<&Path>) -> i32 {
    let target = if file.is_empty() {
        match config::load_config(config) {
            Ok(config) => config.str("logging", "file", ""),
            Err(exc) => {
                eprintln!("FAIL {exc}");
                return 1;
            }
        }
    } else {
        file.to_string()
    };
    if target.is_empty() {
        println!("no log file configured");
        return 1;
    }
    match crate::logs::scrub_file(&target) {
        Ok(replaced) => {
            println!("redacted {replaced} token occurrence(s) in {target}");
            0
        }
        Err(exc) => {
            eprintln!("FAIL {exc}");
            1
        }
    }
}

// -------------------------------------------------------------------------------------- entry

/// `ompwire <command>`; the exit code is Python's.
pub fn run(argv: &[String]) -> i32 {
    match parse(argv) {
        Outcome::Print(text) => {
            println!("{}", text.trim_end_matches('\n'));
            0
        }
        Outcome::Exit(code) => code,
        Outcome::Run { command, config } => match command {
            Command::Help { topic } => cmd_help(&topic),
            Command::Chat { query, cwd, key } => cmd_chat(config.as_deref(), &query, &cwd, &key),
            Command::Sessions => cmd_sessions(config.as_deref()),
            Command::Config => cmd_config(config.as_deref()),
            Command::Schedule(args) => cmd_schedule(*args),
            Command::Gateway(args) => cmd_gateway(&args, config.as_deref()),
            Command::Doctor => cmd_doctor(config.as_deref()),
            Command::Update {
                edge,
                check,
                force,
                restart,
            } => crate::update::run(&crate::update::Options {
                edge,
                check,
                force,
                restart,
            }),
            Command::Status => crate::status::run(config.as_deref()),
            Command::Restart => {
                println!("gateway: {}", crate::update::restart_gateway(20.0));
                0
            }
            Command::Setup {
                yes,
                force,
                install_omp,
            } => crate::setup::run(yes, force, install_omp),
            Command::Uninstall {
                yes,
                dry_run,
                keep_config,
                force,
            } => crate::uninstall::run(&crate::uninstall::Options {
                yes,
                keep_config,
                force,
                dry_run,
            }),
            Command::ScrubLogs { file } => cmd_scrub(&file, config.as_deref()),
            Command::Version => cmd_version(),
        },
    }
}

pub fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(run(&argv) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The help Python printed, byte for byte. It is the first thing a new machine shows, so it is
    /// pinned here rather than described.
    const TOP_HELP: &str = "\
usage: ompwire [-h] [-V] [--config CONFIG] command ...

Chat harness driving an OMP agent over its RPC mode

positional arguments:
  command
    help           show help for a command
    chat           talk to the agent from this terminal
    doctor         verify the agent, the session store and the bot token
    sessions       list recorded sessions
    config         show resolved configuration
    update         update to the newest release (or the tip of main)
    setup          check for omp, then write the agent config
    uninstall      remove ompwire: config, state, data, package
    schedule       run one turn or one command on a timer, unattended
    gateway        start, update, remove, list and control gateway bots
    status         what this installation is set to, and whether it is running
    restart        restart a running gateway so new code is used
    scrub-logs     replace bot tokens already written to a log file
    version        print the installed version and installer

options:
  -h, --help       show this help message and exit
  -V, --version    show program's version number and exit
  --config CONFIG  path to config.toml

common flows:
  ompwire setup                     first machine: check the agent, write config and .env
  ompwire doctor                    verify agent, store and each gateway credential
  ompwire gateway list              bots, credentials and whether they run
  ompwire gateway start             pick a platform, add or update a bot, run it
  ompwire gateway remove            remove a bot; keep or delete its sessions and log
  ompwire gateway logs telegram     follow its journal
  ompwire update [--edge]           newest release, or the tip of main (restarts gateways)
  ompwire restart                   restart the gateway without updating
  ompwire status                    settings and whether the gateway is running
  ompwire chat                      chat with the agent from this terminal
  ompwire uninstall --dry-run       see what uninstalling would remove

config: ~/.config/ompwire/config.toml, one folder per bot in ~/.config/ompwire/gateways/
state:  beside it: gateways/<bot>/ (sessions, log), cli/ for ompwire chat
";

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    #[test]
    fn the_help_is_the_one_python_printed() {
        // 78 is argparse's width on an 80-column terminal, which is what Python printed
        assert_eq!(render_help_at(top_spec(), 78), TOP_HELP);
    }

    #[test]
    fn no_arguments_is_a_question_about_this_tool_not_a_chat() {
        let text = no_command_text();
        assert!(text.contains("usage: ompwire"));
        assert!(text.contains("ompwire setup") && text.contains("ompwire gateway list"));
        assert!(text.ends_with("Run `ompwire chat` to talk to the agent."));
    }

    #[test]
    fn every_command_has_a_description_and_examples() {
        for spec in COMMANDS {
            assert!(
                !spec.description.is_empty(),
                "{} has no description",
                spec.name
            );
            assert!(
                spec.epilog.starts_with("examples:"),
                "{} has no examples",
                spec.name
            );
            assert!(!spec.help.is_empty(), "{} has no help line", spec.name);
        }
    }

    #[test]
    fn help_for_one_command_shows_its_examples() {
        let text = help_for("setup");
        assert!(text.starts_with("usage: ompwire setup"));
        assert!(text.contains("ompwire setup --yes"));
        assert!(text.contains("examples:"));
    }

    #[test]
    fn the_version_banner_is_the_crate_version() {
        assert_eq!(version_text(), format!("ompwire {}", crate::VERSION));
    }

    #[test]
    fn the_unit_entry_point_is_hidden_but_parses() {
        assert!(!help_for("gateway").contains("_run"));
        match parse(&argv(&["gateway", "_run", "telegram"])) {
            Outcome::Run { command, .. } => match command {
                Command::Gateway(args) => {
                    assert_eq!(args.action, "_run");
                    assert_eq!(args.name, "telegram");
                    assert!(!args.force);
                }
                _ => panic!("expected the gateway command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn an_unknown_command_exits_two() {
        assert_eq!(run(&argv(&["serve"])), 2);
        assert_eq!(run(&argv(&["service"])), 2);
        assert_eq!(run(&argv(&["gateway", "add", "telegram"])), 2);
    }

    #[test]
    fn an_unknown_flag_exits_two() {
        assert_eq!(run(&argv(&["gateway", "start", "--nope"])), 2);
    }

    #[test]
    fn help_for_an_unknown_command_exits_two() {
        assert_eq!(run(&argv(&["help", "nonsense"])), 2);
    }

    #[test]
    fn a_negative_group_id_is_one_value_not_a_flag() {
        assert_eq!(
            join_negative_ids(&argv(&["--groups", "-1001,-1002:all"])),
            argv(&["--groups=-1001,-1002:all"])
        );
        // a flag stays a flag: only a leading digit makes the next word a value
        assert_eq!(
            join_negative_ids(&argv(&["--groups", "--yes"])),
            argv(&["--groups", "--yes"])
        );
    }

    #[test]
    fn a_command_schedule_keeps_its_shell_command_separate_from_its_subcommand() {
        match parse(&argv(&[
            "schedule",
            "add",
            "disk",
            "--cron",
            "30 3 * * *",
            "--command",
            "~/bin/clean.sh",
            "--no-start",
        ])) {
            Outcome::Run { command, .. } => match command {
                Command::Schedule(args) => {
                    assert_eq!(args.action, "add");
                    assert_eq!(args.name, "disk");
                    assert_eq!(args.cron, "30 3 * * *");
                    assert_eq!(args.command, "~/bin/clean.sh");
                    assert!(args.no_start);
                    assert_eq!(args.gateway, "telegram");
                    assert_eq!(args.timezone, "Asia/Jakarta");
                    assert_eq!(args.approval, "yolo");
                    assert!((args.timeout - 1800.0).abs() < f64::EPSILON);
                }
                _ => panic!("expected the schedule command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn a_bare_schedule_lists() {
        match parse(&argv(&["schedule"])) {
            Outcome::Run { command, .. } => match command {
                Command::Schedule(args) => assert_eq!(args.action, "list"),
                _ => panic!("expected the schedule command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn the_config_flag_is_carried_to_the_command() {
        match parse(&argv(&["--config", "/tmp/config.toml", "status"])) {
            Outcome::Run { command, config } => {
                assert!(matches!(command, Command::Status));
                assert_eq!(config.as_deref(), Some(Path::new("/tmp/config.toml")));
            }
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn the_gateway_name_flag_wins_over_the_positional_one() {
        match parse(&argv(&["gateway", "start", "work", "--name", "pagi"])) {
            Outcome::Run { command, .. } => match command {
                Command::Gateway(args) => {
                    assert_eq!(args.name, "work");
                    assert_eq!(args.name_flag, "pagi");
                }
                _ => panic!("expected the gateway command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn a_flag_set_to_an_empty_choice_is_accepted() {
        match parse(&argv(&["gateway", "update", "work", "--group-mode", ""])) {
            Outcome::Run { command, .. } => match command {
                Command::Gateway(args) => assert_eq!(args.group_mode, ""),
                _ => panic!("expected the gateway command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn a_choice_outside_the_list_is_refused() {
        assert_eq!(run(&argv(&["schedule", "disk"])), 2);
        assert_eq!(
            run(&argv(&["schedule", "add", "x", "--approval", "deny"])),
            2
        );
    }

    #[test]
    fn the_help_flag_prints_that_commands_help_not_the_top_one() {
        match parse(&argv(&["gateway", "--help"])) {
            Outcome::Print(text) => {
                assert!(text.starts_with("usage: ompwire gateway"));
                assert!(text.contains("--platform"));
            }
            _ => panic!("expected help"),
        }
        match parse(&argv(&["--version"])) {
            Outcome::Print(text) => assert_eq!(text, version_text()),
            _ => panic!("expected the version"),
        }
    }

    #[test]
    fn python_repr_quotes_strings_and_spells_lists_the_same_way() {
        assert_eq!(python_repr(&serde_json::json!("abc")), "'abc'");
        assert_eq!(python_repr(&serde_json::json!(true)), "True");
        assert_eq!(python_repr(&serde_json::json!(20)), "20");
        assert_eq!(python_repr(&serde_json::json!(["a", "b"])), "['a', 'b']");
        assert_eq!(python_repr(&serde_json::json!(null)), "None");
    }

    #[test]
    fn the_setup_command_does_not_read_the_gateway_token_flag() {
        // the bug was a parsed flag set that cmd_setup did not know about; here the parser is the
        // one place both sides read, and --yes alone is yes, not force and not install-omp
        match parse(&argv(&["setup", "--yes"])) {
            Outcome::Run { command, .. } => match command {
                Command::Setup {
                    yes,
                    force,
                    install_omp,
                } => {
                    assert!(yes);
                    assert!(!force);
                    assert!(!install_omp);
                }
                _ => panic!("expected the setup command"),
            },
            _ => panic!("expected a runnable command"),
        }
    }

    #[test]
    fn a_unit_without_the_path_is_named_by_doctor() {
        // the failure this guards: the poller starts, then every turn says ACP command not found
        let units = [(
            "ompwire-telegram.service".to_string(),
            "[Service]\nExecStart=/usr/bin/ompwire gateway _run telegram\n".to_string(),
        )];
        let lines = unit_warnings(&units, "/usr/bin");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("predates PATH in its unit"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("ompwire gateway restart telegram"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn help_command_lists_commands() {
        // `ompwire help` prints this, exit 0
        let text = render_help(top_spec());
        for command in ["setup", "gateway", "doctor", "update", "uninstall", "chat"] {
            assert!(text.contains(command), "{command} is missing from the help");
        }
        assert_eq!(run(&argv(&["help"])), 0);
    }

    #[test]
    fn the_cli_adds_lists_and_shows_a_command_schedule() {
        // `--command` once shadowed the subcommand the CLI dispatches on: every
        // `ompwire schedule ...` printed the main help and did nothing
        let _sandbox = crate::paths::Sandbox::new();
        assert_eq!(
            run(&argv(&[
                "schedule",
                "add",
                "disk",
                "--cron",
                "30 3 * * *",
                "--no-start",
                "--command",
                "~/bin/clean.sh",
            ])),
            0
        );
        assert_eq!(
            crate::schedules::get("disk").expect("disk").command,
            "~/bin/clean.sh"
        );
        assert_eq!(run(&argv(&["schedule", "list"])), 0);
        assert_eq!(run(&argv(&["schedule", "show", "disk"])), 0);
    }
}

#[cfg(test)]
mod doctor_tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::Sandbox;

    struct Stub {
        identity: String,
    }

    impl Machine for Stub {
        fn agent_path(&self, command: &str) -> Option<String> {
            Some(format!("/usr/bin/{command}"))
        }

        fn handshake(&self, _command: &str, _config: &Config) -> Result<Handshake, String> {
            Ok(Handshake {
                session: "abc12345".into(),
                provider: "a".into(),
                model: "b".into(),
                thinking: "high".into(),
                models: 1,
                levels: vec!["off".into(), "high".into()],
            })
        }

        fn bot_identity(&self, _token: &str) -> String {
            self.identity.clone()
        }

        fn mcp_servers(&self) -> Vec<String> {
            vec!["obsidian".into(), "context7".into()]
        }
    }

    fn fixture(allowed: &str) -> Sandbox {
        let sandbox = Sandbox::new();
        std::fs::create_dir_all(crate::paths::config_dir()).expect("config dir");
        std::fs::write(
            crate::paths::config_file(),
            format!(
                "[agent]\ncwd = \"/srv/app\"\n\n[telegram]\nallowed_users = {allowed}\n\n\
                 [session]\nstore = \"{}\"\n\n[logging]\nfile = \"{}\"\n",
                sandbox.path().join("s.db").display(),
                sandbox.path().join("l.log").display()
            ),
        )
        .expect("config");
        let gateway = crate::paths::gateway_dir("telegram");
        std::fs::create_dir_all(&gateway).expect("gateway dir");
        std::fs::write(
            gateway.join("gateway.toml"),
            format!(
                "[gateway.telegram]\ntype = \"telegram\"\nenabled = true\nallowed_users = {allowed}\n\
                 home_channel = 111\n"
            ),
        )
        .expect("definition");
        std::fs::write(gateway.join(".env"), "TELEGRAM_BOT_TOKEN=111:tok\n").expect("credential");
        sandbox
    }

    #[test]
    fn doctor_prints_the_allowed_users() {
        let _sandbox = fixture("[111, 222]");
        let (code, text) = doctor_report(
            Some(&crate::paths::config_file()),
            &Stub {
                identity: "test_bot".into(),
            },
        );
        assert_eq!(code, 0);
        assert!(text.contains("ok   gateway telegram: @test_bot"));
        assert!(text.contains("ok   allowed users for telegram: 111, 222"));
        assert!(text.contains("ok   agent command: /usr/bin/omp"));
        assert!(
            text.contains("ok   RPC-UI handshake: session abc12345 · model a/b · thinking high")
        );
        assert!(text.contains("ok   mcp: omp loads obsidian, context7 from its own mcp.json"));
        assert!(text.ends_with(&format!("ready · ompwire {}\n", crate::VERSION)));
    }

    #[test]
    fn doctor_flags_an_empty_allow_list() {
        let _sandbox = fixture("[]");
        // nobody may talk to the bot: that is said plainly, and it is not a failed check
        let (code, text) = doctor_report(
            Some(&crate::paths::config_file()),
            &Stub {
                identity: "test_bot".into(),
            },
        );
        assert_eq!(code, 0);
        assert!(text.contains("allowed users for telegram: none"));
        assert!(text.contains("nobody can talk"));
    }

    #[test]
    fn doctor_names_a_python_whatsapp_link_as_needing_a_relink() {
        let _sandbox = Sandbox::new();
        std::fs::create_dir_all(crate::paths::config_dir()).expect("config dir");
        std::fs::write(crate::paths::config_file(), "[agent]\ncwd = \"/srv/app\"\n")
            .expect("config");
        let gateway = crate::paths::gateway_dir("wa");
        std::fs::create_dir_all(&gateway).expect("gateway dir");
        std::fs::write(
            gateway.join("gateway.toml"),
            "[gateway.wa]\ntype = \"whatsapp\"\nenabled = true\nallowed_users = [\"628\"]\n",
        )
        .expect("definition");
        // only the old whatsmeow store: a different schema, so this version cannot read the link
        std::fs::write(gateway.join(crate::wa_client::LEGACY_SESSION_FILE), "").expect("legacy");

        let (code, text) = doctor_report(
            Some(&crate::paths::config_file()),
            &Stub {
                identity: String::new(),
            },
        );
        assert!(
            text.contains("whatsapp.db is a Python install's link"),
            "the old store must be named, not silently ignored: {text}"
        );
        assert!(text.contains("FAIL gateway wa: no linked WhatsApp device"));
        assert_eq!(
            code, 0,
            "doctor reports a credential problem without failing"
        );
    }
}
