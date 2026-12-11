//! Interactive `omp login` driven through the chat.
//!
//! The CLI prints an OAuth URL, waits for the browser, then asks for the final redirect URL or
//! code. A pty is required because omp checks for a terminal; the session keeps the prompts
//! readable and forwards one line of user input at a time.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::catalog::strip_ansi;

static URL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>]+"#).unwrap());
static CODE_PROMPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(authorization code|paste your .*api key|paste the key or token)").unwrap()
});
static SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(logged in|login successful|authenticated|credentials stored)").unwrap()
});
static FAILURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(login failed|unknown oauth provider|denied|expired)").unwrap()
});

/// The line filter and the verdict, without a process: what the chat hears and when it is done.
#[derive(Default)]
pub struct LoginTranscript {
    pub url: String,
    pub url_announced: bool,
    pub code_announced: bool,
    pub awaiting_code: bool,
    pub tail: Vec<String>,
    /// the pty's unterminated line: a key prompt is a redrawn TUI line with no newline
    pub buffer: String,
}

impl LoginTranscript {
    pub fn new() -> LoginTranscript {
        LoginTranscript::default()
    }

    /// One complete line; true when it must reach the chat.
    pub fn handle(&mut self, line: &str) -> bool {
        if line.trim().is_empty() {
            return false;
        }
        self.tail.push(line.to_string());
        let excess = self.tail.len().saturating_sub(40);
        if excess > 0 {
            self.tail.drain(..excess);
        }
        if self.url.is_empty()
            && let Some(found) = URL_RE.find(line)
        {
            self.url = found.as_str().to_string();
        }
        if CODE_PROMPT_RE.is_match(line) {
            self.awaiting_code = true;
            if self.code_announced {
                return false; // omp redraws its prompt; tell the chat once
            }
            self.code_announced = true;
        }
        if !self.url.is_empty() && line.contains(self.url.as_str()) {
            if self.url_announced {
                return false; // the same URL repeated by a redraw
            }
            self.url_announced = true;
        }
        true
    }

    /// Feed decoded pty text: the lines to forward, and whether the code prompt is armed now.
    ///
    /// A key prompt never leaves the buffer as a "line", so it is peeked at too: without this,
    /// `awaiting_code` only turns true after the process exits and the chat relay never fires.
    /// Once the prompt is armed, the partial buffer stops being echoed as chat lines.
    pub fn feed(&mut self, text: &str) -> (Vec<String>, bool) {
        let mut forwarded = Vec::new();
        self.buffer.push_str(text);
        while let Some(end) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=end).collect();
            let line = line.trim_end().to_string();
            if self.handle(&line) {
                forwarded.push(line);
            }
        }
        let mut code_prompt = false;
        if !self.awaiting_code && CODE_PROMPT_RE.is_match(&strip_ansi(&self.buffer)) {
            self.awaiting_code = true;
            if !self.code_announced {
                self.code_announced = true;
                code_prompt = true;
            }
        }
        (forwarded, code_prompt)
    }

    /// Flush a partial last line before the verdict; returns (lines to forward, the tail as text).
    pub fn finish(&mut self) -> (Vec<String>, String) {
        let mut forwarded = Vec::new();
        let partial = self.buffer.trim().to_string();
        self.buffer.clear();
        if !partial.is_empty() && self.handle(&partial) {
            forwarded.push(partial);
        }
        (forwarded, self.tail.join("\n"))
    }
}

/// Success markers win over the exit code, and failure markers win over a zero exit.
pub fn verdict(output: &str, exit_code: i32) -> bool {
    SUCCESS_RE.is_match(output) || (exit_code == 0 && !FAILURE_RE.is_match(output))
}

pub struct LoginOptions {
    pub target: Option<String>,
    pub command: String,
    pub menu_index: Option<u32>,
    pub on_line: LineFn,
    pub on_exit: ExitFn,
}

impl LoginOptions {
    pub fn new(
        command: impl Into<String>,
        on_line: impl Fn(&str) + Send + Sync + 'static,
        on_exit: impl Fn(bool, &str) + Send + Sync + 'static,
    ) -> LoginOptions {
        LoginOptions {
            target: None,
            command: command.into(),
            menu_index: None,
            on_line: Box::new(on_line),
            on_exit: Box::new(on_exit),
        }
    }
}

/// A line from the login process, as the chat receives it.
pub type LineFn = Box<dyn Fn(&str) + Send + Sync>;
/// (ok, the tail of the run) once the process is gone.
pub type ExitFn = Box<dyn Fn(bool, &str) + Send + Sync>;
type CodePromptFn = Box<dyn Fn() + Send + Sync>;

/// One `omp login` run, streamed line by line to a callback.
pub struct LoginSession {
    inner: Arc<LoginInner>,
}

struct LoginInner {
    on_line: LineFn,
    on_exit: ExitFn,
    on_code_prompt: Mutex<CodePromptFn>,
    transcript: Mutex<LoginTranscript>,
    /// our write end; the pump thread owns the read end, so closing this never races a read
    writer: Mutex<Option<OwnedFd>>,
    child: Mutex<Option<Child>>,
    started_at: Instant,
    exit_code: Mutex<Option<i32>>,
    /// set by close(): the process was killed, whether or not it has been reaped yet
    closed: AtomicBool,
}

impl Drop for LoginInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }
}

impl LoginSession {
    /// Open the pty and start `omp login`; the pump and the menu picker run on their own threads.
    pub fn start(options: LoginOptions) -> io::Result<LoginSession> {
        let pty = nix::pty::openpty(None, None).map_err(io::Error::other)?;
        let master_read = pty.master;
        let writer = master_read.try_clone()?;
        let slave = pty.slave;
        let mut argv = vec![options.command.clone(), "login".to_string()];
        if let Some(target) = options.target.as_ref().filter(|target| !target.is_empty()) {
            argv.push(target.clone());
        }
        let mut builder = Command::new(&argv[0]);
        builder.args(&argv[1..]);
        let (stdin, stdout, stderr) = (slave.try_clone()?, slave.try_clone()?, slave.try_clone()?);
        builder
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        builder.process_group(0);
        let child = builder.spawn()?;
        drop(slave);
        let inner = Arc::new(LoginInner {
            on_line: options.on_line,
            on_exit: options.on_exit,
            on_code_prompt: Mutex::new(Box::new(|| {})),
            transcript: Mutex::new(LoginTranscript::new()),
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(Some(child)),
            started_at: Instant::now(),
            exit_code: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let pump = inner.clone();
        std::thread::spawn(move || pump_run(pump, master_read));
        if let Some(index) = options.menu_index {
            // provider id unknown: pick it from omp's own numbered menu instead
            let inner = inner.clone();
            std::thread::spawn(move || choose_from_menu(inner, index));
        }
        Ok(LoginSession { inner })
    }

    pub fn set_on_code_prompt(&self, callback: impl Fn() + Send + Sync + 'static) {
        *self.inner.on_code_prompt.lock().unwrap() = Box::new(callback);
    }

    pub fn url(&self) -> String {
        self.inner.transcript.lock().unwrap().url.clone()
    }

    pub fn awaiting_code(&self) -> bool {
        self.inner.transcript.lock().unwrap().awaiting_code
    }

    pub fn started_at(&self) -> Instant {
        self.inner.started_at
    }

    pub fn exit_code(&self) -> Option<i32> {
        *self.inner.exit_code.lock().unwrap()
    }

    pub fn alive(&self) -> bool {
        alive(&self.inner)
    }

    /// Forward one line of user input (the authorization code, usually).
    pub fn send(&self, text: &str) -> bool {
        send_line(&self.inner, text)
    }

    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.inner.child.lock()
            && let Some(child) = child.as_mut()
        {
            let _ = child.kill();
        }
        // the writer is ours; the pump thread keeps the read end, so this cannot race its read
        self.inner.writer.lock().unwrap().take();
    }
}

fn alive(inner: &LoginInner) -> bool {
    if inner.closed.load(Ordering::SeqCst) {
        return false;
    }
    match inner.child.lock().unwrap().as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => false,
    }
}

fn send_line(inner: &LoginInner, text: &str) -> bool {
    if !alive(inner) {
        return false;
    }
    let writer = inner.writer.lock().unwrap();
    let Some(fd) = writer.as_ref() else {
        return false;
    };
    let line = format!("{}\n", text.trim());
    if nix::unistd::write(fd, line.as_bytes()).is_err() {
        return false;
    }
    let mut state = inner.transcript.lock().unwrap();
    state.awaiting_code = false;
    state.code_announced = false; // a rejected code means omp asks again
    true
}

fn pump_run(inner: Arc<LoginInner>, master: OwnedFd) {
    let mut buffer = [0_u8; 8192];
    loop {
        match nix::unistd::read(&master, &mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let text = strip_ansi(&String::from_utf8_lossy(&buffer[..read]));
                forward(&inner, &text);
            }
        }
    }
    finish(&inner);
}

fn forward(inner: &LoginInner, text: &str) {
    let (lines, code_prompt) = {
        let mut state = inner.transcript.lock().unwrap();
        state.feed(text)
    };
    for line in lines {
        (inner.on_line)(&line);
    }
    if code_prompt {
        (inner.on_code_prompt.lock().unwrap())();
    }
}

fn finish(inner: &LoginInner) {
    let (lines, output) = {
        let mut state = inner.transcript.lock().unwrap();
        state.finish()
    };
    for line in lines {
        (inner.on_line)(&line);
    }
    let code = {
        let mut guard = inner.child.lock().unwrap();
        match guard.as_mut() {
            Some(child) => child.wait().ok().and_then(|status| status.code()),
            None => None,
        }
    };
    *inner.exit_code.lock().unwrap() = code;
    (inner.on_exit)(verdict(&output, code.unwrap_or(-1)), &output);
}

fn choose_from_menu(inner: Arc<LoginInner>, index: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let seen = inner.transcript.lock().unwrap().tail.join("");
        if seen.contains("Select a provider") {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    std::thread::sleep(Duration::from_millis(600));
    send_line(&inner, &index.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;

    /// The Python tests stubbed the child out; here the transcript is its own value, so the same
    /// cases read the same way without a process.
    fn transcript() -> LoginTranscript {
        LoginTranscript::new()
    }

    #[test]
    fn the_oauth_url_is_captured_and_shown() {
        let mut session = transcript();
        assert!(session.handle("Open this URL: https://auth.example.com/device?code=abc"));
        assert_eq!(session.url, "https://auth.example.com/device?code=abc");
        assert_eq!(session.tail.len(), 1);
    }

    #[test]
    fn a_redrawn_url_is_not_repeated_in_the_chat() {
        let mut session = transcript();
        let url_line = "Open this URL: https://auth.example.com/device?code=abc";
        assert!(session.handle(url_line));
        assert!(!session.handle(url_line));
        assert!(!session.handle(url_line));
        assert_eq!(session.tail.len(), 3);
    }

    #[test]
    fn the_code_prompt_is_announced_once_even_when_omp_redraws_it() {
        let mut session = transcript();
        assert!(session.handle("Paste the authorization code:"));
        assert!(session.awaiting_code);
        assert!(!session.handle("Paste the authorization code:"));
    }

    #[test]
    fn ordinary_output_passes_through() {
        let mut session = transcript();
        assert!(session.handle("Checking credentials…"));
        assert_eq!(session.tail, vec!["Checking credentials…"]);
    }

    #[test]
    fn blank_lines_are_dropped() {
        let mut session = transcript();
        assert!(!session.handle("   "));
        assert!(session.tail.is_empty());
    }

    #[test]
    fn the_tail_keeps_only_the_last_forty_lines() {
        let mut session = transcript();
        for index in 0..60 {
            session.handle(&format!("line {index}"));
        }
        assert_eq!(session.tail.len(), 40);
        assert_eq!(session.tail.last().unwrap(), "line 59");
    }

    #[test]
    fn a_key_prompt_without_a_newline_arms_the_code_state() {
        let mut session = transcript();
        let (lines, code_prompt) =
            session.feed("Checking credentials…\n  paste the key or token: ");
        assert_eq!(lines, vec!["Checking credentials…"]);
        assert!(
            code_prompt,
            "the chat must be told once, while the prompt is still un-terminated"
        );
        assert!(session.awaiting_code);
        let (lines, code_prompt) = session.feed(" again");
        assert!(lines.is_empty());
        assert!(!code_prompt, "a redraw must not announce twice");
    }

    #[test]
    fn a_success_line_wins_over_a_nonzero_exit() {
        assert!(verdict("logged in as you@example.com", 1));
    }

    #[test]
    fn a_failure_line_wins_over_a_zero_exit() {
        assert!(!verdict("login failed: expired code", 0));
    }

    #[test]
    fn a_clean_exit_without_markers_is_a_success() {
        assert!(verdict("credentials stored in ~/.omp", 0));
    }

    #[test]
    fn a_nonzero_exit_without_markers_is_a_failure() {
        assert!(!verdict("something went wrong", 2));
    }

    #[test]
    fn a_partial_last_line_is_flushed_before_the_verdict() {
        let mut session = transcript();
        session.buffer.push_str("logged in");
        let (lines, output) = session.finish();
        assert_eq!(lines, vec!["logged in"]);
        assert!(verdict(&output, 0), "{output}");
        assert!(output.contains("logged in"));
    }

    fn script(root: &Path, name: &str, body: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, body).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn wait_for(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    #[test]
    fn input_is_written_and_the_prompt_state_resets() {
        let sandbox = Sandbox::new();
        let path = script(
            sandbox.path(),
            "omp-login.sh",
            "#!/bin/sh\nprintf 'Paste the authorization code:\\n'\n\
             while IFS= read -r line; do printf 'got:%s\\n' \"$line\"; done\n",
        );
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        let session = LoginSession::start(LoginOptions::new(
            path.to_string_lossy().into_owned(),
            move |line| seen.lock().unwrap().push(line.to_string()),
            |_, _| {},
        ))
        .expect("the fake login starts");
        assert!(
            wait_for(|| session.awaiting_code(), Duration::from_secs(10)),
            "the prompt never armed"
        );

        assert!(session.send("  abc-123  "));
        assert!(!session.awaiting_code());
        assert!(
            wait_for(
                || lines
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|line| line == "got:abc-123"),
                Duration::from_secs(10)
            ),
            "the child never received the code: {:?}",
            lines.lock().unwrap()
        );

        session.close();
        assert!(
            !session.send("abc"),
            "nothing is written once the process is gone"
        );
        assert!(!session.alive());
    }

    #[test]
    fn the_exit_callback_carries_the_verdict() {
        let sandbox = Sandbox::new();
        let path = script(
            sandbox.path(),
            "omp-login.sh",
            "#!/bin/sh\nprintf 'logged in as you@example.com\\n'\nexit 0\n",
        );
        let (tx, rx) = mpsc::channel();
        let session = LoginSession::start(LoginOptions::new(
            path.to_string_lossy().into_owned(),
            |_| {},
            move |ok, output| {
                let _ = tx.send((ok, output.to_string()));
            },
        ))
        .expect("the fake login starts");
        let (ok, output) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the run finishes");
        assert!(ok, "{output}");
        assert_eq!(session.exit_code(), Some(0));
        assert!(output.contains("logged in as you@example.com"));
    }
}
