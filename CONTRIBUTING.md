# Contributing

ompwire is small on purpose. The agent loop, the tools, the memory, context compaction and
the system prompt all live inside OMP; this repo only moves messages and renders them. Before
writing code, check that the change belongs to the transport. If it needs agent state, it
belongs upstream in [OMP](https://omp.sh).

## Setup

```bash
git clone https://github.com/pandudpn/ompwire.git
cd ompwire
make install              # cargo build --release, then a symlink into ~/.local/bin
```

You also need `omp` on `PATH`. The RPC contract tests run the real `omp --mode rpc-ui` and are
`#[ignore]`d, so a machine without an agent still runs everything else with `cargo test`. Two of
them run a short turn, so they need a configured model: `cargo test -- --ignored` when you want
them.

## Before you open a PR

```bash
make lint      # cargo fmt --check, clippy -D warnings
make test      # cargo test --workspace
```

Both run in CI on stable Rust, next to a job that checks `install.sh` in its file and piped
invocation styles and stages a fake release to exercise the asset path, including a tampered
download that must be refused. A red build usually means a real bug: clippy runs with
`-D warnings`, so a lint is a failure, and the workspace covers `xtask` as well as the binary.

Then read [RULES.md](RULES.md): what may change, how to verify it, and why tests must never
touch the machine they run on.

## Commits and branches

- Branch off `main`, one concern per branch, descriptive name (`fix/gateway-start-lock`).
- Do not merge `main` into your branch to "update" it. Rebase or start over; the history stays
  readable and the diff stays yours.
- Commit subjects in the imperative, with a scope when it helps: `fix(service): ...`,
  `docs: ...`, `refactor(gateway): ...`. The body explains why, including what breaks otherwise.
- Docs change with the code they describe; RULES.md says which file gets what.

## Adding a transport

A gateway is one bot on one platform with its own credential and its own systemd unit. The
seams are already there:

1. `gateways::KINDS` and `gateways::IMPLEMENTED` in `gateways.rs`.
2. A `Surface` implementation in `engine.rs`'s terms: `post`, `trace`/`plan`/`reasoning`/`dropped`/`join`
   renderers, a `typing` context, and the button surfaces (`offer_options`, `ask_permission`,
   `offer_schedule`, `send_file`, `notice`). `tg_surface::TelegramSurface` is the reference,
   `wa_surface::WhatsAppSurface` shows the same choices as numbered lists for a platform without
   buttons, and `chat::TerminalSurface` is the smallest one; a rate limit returns
   `engine::FloodWait`, any other send failure returns None.
3. The transport module itself, following `telegram.rs`: polling or webhook in, one
   `engine::ChatAgent` per conversation via a `chat_agent(config, chat_id, key, app)` factory,
   approvals and option answers routed back through the agent's `answer_permission` and
   `pending_options`. It reads its bot from the config's `[gateway]` section (`credential`,
   `allowed_users`, `home_channel`, set by `gateways::apply()`), never from its platform section,
   which holds only platform behaviour.
4. A key prefix the transport owns (`tg:` for Telegram, `wa:` for WhatsApp). Session, preference
   and inflight rows live under it, and resume takes only its own:
   `SessionStore::interrupted(prefix)` and `engine::resume_plan(store_path, prefix)` never look
   at another transport's turns.
5. A `Delivery` for the kind, registered in `delivery::FACTORIES`, so a scheduled run can send
   its report while no poller is running. `TelegramDelivery` is the reference; a platform that
   allows one connection per account hands the report to the running gateway instead
   (`wa_outbox::WhatsAppDelivery`).
6. A credential: a variable per gateway (`Gateway::token_var()` derives it), or, for a platform
   that links a device, a file in the gateway's folder. `gateways::ready()` and
   `gateways::identity()` are where `gateway start`, `list` and `doctor` learn which one it is.
7. Tests next to the existing ones, holding `paths::Sandbox::new()`. No network in tests.

`ompwire chat` is a transport like any other: `chat::TerminalSurface` plus a REPL on
`engine::ChatAgent`. It is not a gateway (no credential, no unit), so it is registered as neither.

A transport that cannot be started is worse than no transport: `gateway start` refuses anything
that is not in `IMPLEMENTED`. A new platform also adds its credential prompt and its check to
`gateways::platform()` and `gateways::verify()`, so `gateway start` can ask for it and prove it
before anything is saved. Its `Platform` carries `credential_steps` and `user_id_steps`: the
numbered how-to printed before each question, so nobody has to leave the terminal to learn
where a token or a user id comes from. A test fails for an implemented platform without them.

## Releases

Nobody types a version three times. `cargo xtask version` owns it and writes `Cargo.toml` and
`Cargo.lock` together, and the workflow refuses a tag that disagrees with either file:

```bash
cargo xtask version show            # what the files say
cargo xtask version bump patch      # write the next patch into both files
cargo xtask version check v0.18.1   # the guard the workflow runs
```

`cargo xtask` is the alias `.cargo/config.toml` defines for `cargo run --package xtask --`, so
the workflow and a developer run the same code.

Two ways to cut a release, both from the Actions tab or the terminal:

```bash
# 1. the button computes the tag for you
gh workflow run release -f bump=patch

# 2. or tag it yourself, after bumping
cargo xtask version bump patch
git commit -am "chore(release): v$(cargo xtask version show | awk '{print $1}')"
git tag -a v0.18.1 -m "ompwire 0.18.1" && git push origin v0.18.1
```

The release body is not typed by hand either. `cargo xtask notes` walks the main line
between the previous tag and this one. A merged pull request becomes one entry linked to it, with
its own commits folded in; a commit made on main links the commit. Each entry names its authors by
GitHub login, as in `(#9 @pandudpn)`. Subjects are parsed as conventional commits and grouped
into Breaking changes, Features, Fixes, Performance, Refactoring, Documentation, Tests, Build and
CI. A Contributors section lists everyone once, and New contributors names anyone whose first
commit ships in this release. Version bumps and
their reverts are left out. Write commits and pull request titles worth reading, because they
become the release page:

```bash
cargo xtask notes --to v0.18.1            # preview before tagging
```

A release can also speak in a person's voice. Commit a `SUMMARY.md` with the release title and a
short version of what it brings, and it is placed above the generated body. The bump clears the
file, so one release's words never speak for the next.

`--generate-notes` is not used: it sees merged pull requests only, so every commit made straight
on main would be missing.

Either way one workflow run does the rest: refuse a tag that disagrees with `Cargo.toml` or
`Cargo.lock`, run `cargo fmt --check`, clippy and the suite, build the static `x86_64` and
`aarch64` binaries with `cross` for `*-unknown-linux-musl`, check that the `x86_64` one reports
this version and links no libc, package each tarball with `README.md` and `LICENSE` beside the
binary plus a `SHA256SUMS`, install that tarball through `install.sh` and compare the version it
reports, then attach the same artifacts to the GitHub release. The tarballs are built once and
promoted, so the release page carries exactly what was tested.

A version with a suffix (`v0.18.1-rc.1`) is published as a prerelease. `install.sh` only resolves
`^vX.Y.Z$`, so a prerelease is never what `curl … | bash` picks up.

`gh workflow run release -f bump=patch` builds the bump commit and the tag inside the runner and
pushes nothing at first. The other jobs test, install, and build that exact commit from a bundle
artifact. Only the publish job pushes it, after every gate has passed, with one atomic push of
the branch and the tag over the release deploy key (the one actor the main ruleset admits without
status checks). A failed gate therefore leaves `main` and the tags as they were. The same run
publishes because a tag pushed by `GITHUB_TOKEN` does not trigger a second run.

A dispatch is refused before anything is staged when `main` moved after the button was pressed,
or when `HEAD` already carries a release tag. Pressing the button twice therefore releases once.
Re-releasing an existing tag is a dispatch with `bump=none`.

## Questions

Open an issue: the templates ask for what a report needs. Small fixes can go straight to a pull
request; for anything larger, open an issue first so the shape is agreed before the code. For
anything that looks like a security problem, read [SECURITY.md](SECURITY.md) first and do not
open a public issue.
