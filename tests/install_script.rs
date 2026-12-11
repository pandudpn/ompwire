//! The installer is the first thing a stranger runs, so its surface is tested too.
//!
//! Port note: the Python suite installed through uv/pipx, so its assertions named those tools.
//! The Rust installer writes a release binary (or builds with cargo) into `~/.local/bin`, so the
//! flags below are the same and the tool-specific wording is not.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("install.sh")
}

fn run(args: &[&str], stdin: Option<String>) -> Output {
    let mut command = Command::new("bash");
    command.args(args);
    command.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().expect("bash");
    if let Some(text) = stdin {
        child
            .stdin
            .as_mut()
            .expect("stdin was piped")
            .write_all(text.as_bytes())
            .expect("write the script");
    }
    child.wait_with_output().expect("the installer ran")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn help_works_as_a_file() {
    let output = run(&[script().to_str().expect("path"), "--help"], None);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("raw.githubusercontent.com/pandudpn/ompwire/main/install.sh"),
        "{text}"
    );
    assert!(text.contains("--no-setup"), "{text}");
}

#[test]
fn help_works_when_piped() {
    // `curl … | bash -s -- --help` must behave: $0 is "bash", not a path
    let body = std::fs::read_to_string(script()).expect("install.sh");
    let output = run(&["-s", "--", "--help"], Some(body));
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("Install ompwire"));
    assert!(!stderr(&output).contains("can't read bash"));
}

#[test]
fn unknown_flag_is_an_error() {
    let output = run(&[script().to_str().expect("path"), "--bogus"], None);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("unknown argument: --bogus"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn ref_without_a_value_is_an_error() {
    let output = run(&[script().to_str().expect("path"), "--ref"], None);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--ref needs a value"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn the_script_is_posix_shell_clean() {
    // it is invoked as bash, but the body stays sh-compatible for `sh install.sh`
    let output = Command::new("sh")
        .arg("-n")
        .arg(script())
        .output()
        .expect("sh -n");
    assert!(output.status.success(), "{}", stderr(&output));
}
