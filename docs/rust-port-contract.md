# Rust port: module contract (working doc, deleted before merge)

The Python package `src/ompwire/*.py` is the **behavioural spec**. Port each module to
`src/<module>.rs` with the same name (crate root is `src/main.rs`, modules declared there).
Behaviour, wire formats, file formats, user-visible text (help, cards, notices, errors) must
match byte-for-byte unless this doc says otherwise. Comments: keep the *why* comments that
matter, drop narration.

## Crate rules

- Edition 2024, deps already in `Cargo.toml`. Do not add crates without a reason in the PR.
- Async runtime: tokio. Blocking file/sqlite calls are fine on the caller; long blocking work
  (subprocess wait, pty) goes through `tokio::task::spawn_blocking` or tokio's process API.
- Errors: `anyhow::Result` at command/handler boundaries; `thiserror` enums where callers
  branch on the kind (e.g. `rpc::AgentError::{Timeout, Failed, Exited}`, `GatewayError`).
- Logging: `tracing` (`info!`, `warn!`). `logs.rs` owns redaction of bot tokens.
- **Paths: never build a path from `$HOME` or `~` yourself.** Use `crate::paths::*`
  (`paths::config_dir()`, `paths::gateway_dir(name)`, `paths::unit_dir()`, `paths::expand(...)`,
  `paths::omp_dir()` ...). Add a function to `paths.rs` if you need a new location.
- **Tests never touch the live install.** Every test that reaches a path holds
  `let _sb = crate::paths::Sandbox::new();` for its whole body (it also serialises such tests,
  disables systemd, and fakes the agent at `/usr/bin/omp`).
- Config: `crate::config::Config` is a dynamic JSON map. Read with
  `config.str(section, key, default)`, `.f64`, `.i64`, `.bool`, `.list`, `.value`, `.section`.
  These mirror Python's `str(config.get(...) or default)` semantics.
- Port the Python tests in `tests/test_<module>.py` to `#[cfg(test)] mod tests` in the same
  file (unit-level) or `tests/<name>.rs` (CLI-level, via `assert_cmd`-free std::process with the
  built binary at `env!("CARGO_BIN_EXE_ompwire")`). Keep test names readable
  (`a_runtime_toggle_beats_the_config_file`). Tests that pinned Python internals (monkeypatching
  a private function) are re-expressed against behaviour, not dropped.
- `cargo clippy --all-targets -- -D warnings` and `cargo fmt` must be clean on your files.

## Shared types (owner in brackets)

- `paths` [done], `config` [done]
- `store::SessionStore` [wave1]: `open(path) -> Result<Self>`, same tables/SQL as store.py
  (existing `sessions.db` files must keep working), `SessionRecord`.
- `format` [wave1]: `uptime`, `now_wib`, `wib_time`, `tokens`, `clip`, `TOOL_LINE_WIDTH`,
  `humanize_token_report`.
- `gateways::Gateway` [wave1b], `GatewayError`, `Platform`. Same TOML on disk.
- `rpc` [wave1]: async client. Shape:
  ```rust
  pub struct Update { pub kind: String, pub session_id: String, pub raw: serde_json::Value }
  impl Update { pub fn text(&self) -> String }
  pub enum AgentError { NotFound(String), Timeout(String), Failed(String), Exited(String) }
  pub type DialogFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Option<Value>> + Send + Sync>;
  pub struct AgentClient { ... }   // cheap to clone (Arc inside)
  impl AgentClient {
      pub fn new(opts: ClientOptions) -> Self;  // command,args,cwd,env,startup_timeout
      pub async fn start(&self) -> Result<(), AgentError>;
      pub fn updates(&self) -> tokio::sync::mpsc::UnboundedReceiver<Update> // taken once
      pub fn set_dialog_handler(&self, f: DialogFn);
      pub async fn request(&self, command: &str, params: Value, timeout: Duration) -> Result<Value, AgentError>;
      pub async fn prompt(&self, text: &str, images: Vec<Value>, timeout: Duration) -> Result<PromptResult, AgentError>;
      // plus every typed helper rpc.py has: state, models, thinking_levels, set_model,
      // set_thinking, new_session, fork, compact, abort, steer, follow_up, session_stats,
      // set_session_name, export_html, btw, subagents, handoff, close, alive, session_id(), session_file()
  }
  ```
  `close()` = close stdin, wait grace, SIGTERM, wait, SIGKILL. The child gets its own
  process group off nothing: it inherits ours like Python did.
- `engine::Surface` [wave2]: `#[async_trait] trait Surface: Send + Sync` with the same
  methods as the Python ABC (render methods sync, I/O async). `FloodWait(f64)` error.
- `attachments::Outgoing { path, size }` + `as_photo()` [wave1].
- `delivery::Delivery` trait [wave3].

## WhatsApp

neonize/whatsmeow is replaced by `whatsapp-rust` 0.8 (sqlite storage). Its device store
is a different schema from whatsmeow's `whatsapp.db`, so an existing link cannot be
carried over: the Rust gateway keeps its session in `gateways/<name>/whatsapp-rs.db`, and
`doctor`/`gateway list` report a gateway that only has the old file as "needs relink"
with the command to fix it. Every other WhatsApp behaviour (numbered answers, group
addressing, outbox, QR/pairing code linking, banners) is ported as-is.

## Install / update

There is no venv any more. Install modes: `binary` (release asset under `~/.local/bin`),
`checkout` (cargo build from a git checkout, `target/release/ompwire`), `cargo`
(`cargo install`). `update.py`'s uv/pipx detection is replaced by these three.
