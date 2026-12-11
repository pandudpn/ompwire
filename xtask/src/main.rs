//! Repository tasks that live next to the code they touch.
//!
//! Two scripts used to do this in Python (`scripts/release/version.py` and
//! `scripts/release/notes.py`). They are now one command, so the release workflow and a
//! developer run the same code:
//!
//!   cargo xtask version show
//!   cargo xtask version bump minor
//!   cargo xtask version check v1.4.0
//!   cargo xtask notes --to v1.4.0 --write RELEASE_NOTES.md
//!
//! `.cargo/config.toml` aliases `cargo xtask` to `cargo run --package xtask --`.

mod notes;
mod version;

use std::process::ExitCode;

const USAGE: &str = "\
Repository tasks for ompwire.

  xtask version show                      the version the repository declares
  xtask version latest                    the newest version tag
  xtask version bump <kind> [--from TAG]  compute the next version, write it, print it
  xtask version check <tag>               fail unless the tag matches the files
  xtask notes [--from TAG] [--to TAG] [--summary FILE] [--write FILE]

`bump` takes major, minor, patch, or an explicit version.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some(command) = args.first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let rest = &args[1..];
    let outcome = match command.as_str() {
        "version" => version::main(rest),
        "notes" => notes::main(rest),
        other => Err(format!("unknown task: {other} (expected version or notes)")),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}
