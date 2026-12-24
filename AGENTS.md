# AGENTS.md

Rules for anyone, human or agent, working on Rustbucket. How a subsystem
works is documented in its module comment. Read that before you change it.

Keep this file short. A line belongs here only if it applies before you know
which file to open and the code or a failing check would not tell you.

## What Rustbucket is

A daemon-first, extensible coding agent harness in Rust. Think "Neovim for
coding agents": a small core whose defaults are Lua scripts you can replace.

```
TUI  ─── Unix socket, NDJSON ───  Daemon
(render + input)                  (state + logic + LLM calls)
```

**Boundary rule**: behavior goes in the daemon, presentation goes in the TUI.
When in doubt, put it in the daemon. `rustbucket run` and `rustbucket send`
are daemon clients too.

## Boundaries

Each crate under `crates/` says what it is for at the top of its `lib.rs`.
`runtime/` holds the Lua components that always load, with their docs in
`runtime/doc/`. `plugins/` holds optional ones.

`crates/rustbucket/tests/e2e/workspace.rs` holds the allowed crate graph and
fails on a new edge. The TUI never links providers, tools, agent or engine
code. `rb-script` never names the engine: it declares a trait and the engine
implements it.

## Rules

General:

- Remove obsolete code. Leave no alias or shim behind a rename.
- `docs/` is for public, user-facing docs only. Design notes, plans and
  reviews stay out of the repository.

Daemon:

- A new operation is a `ClientRequest` variant, an `Engine` method and an arm
  in `rb-daemon/src/dispatch.rs`. A command that headless clients also run is
  a daemon command (`rb-script/src/commands/`), not a request.
- A subsystem is a struct with private fields that `Engine` holds as one
  field. Callers go through its methods, never its fields.
- `Engine::schedule` decides what a freed or woken session starts next. A
  `TurnSlot` is the one way to hold a session's turn.

Tools and processes:

- Every tool call runs through `ToolExecutor`. Never call `tool.run` from a
  turn path. Permission checks happen before the tool, not inside it.
- Every `tool_use` gets exactly one `tool_result`, also after a cancel, a
  denial or a restart. Providers reject a request that lacks one.
- A process that a tool, hook, monitor or MCP server causes starts through
  the session's `Exec`, never `Command::new`. Only the daemon's own fixed
  probes and a provider's credential command stay outside it.
- Input that can make a library slow or large (web pages, images) is handled
  in a helper process, never in the daemon.
- The file tools' path boundary is a guardrail against accidents, not a
  sandbox. `shell` is not path-confined.
- The plan-mode command catalog (`read_only_shell.lua`) is an allowlist. When
  in doubt, a command stays out.

Prompt and sessions:

- Nothing that changes between requests enters the system prompt: it would
  break the provider's cache.
- `prompt_golden.txt` pins the default prompt. A change costs every user a
  cache miss, so bless it only on purpose (`RB_BLESS_PROMPT=1`).
- The session log is append-only and a storage format. Bump
  `SESSION_FORMAT_VERSION` only when the format changes. A new file in a
  session directory gets a line in `rb-agent/src/session/LAYOUT.md`.

Lua:

- Module names under `runtime/` are public: users `require` and replace them.
- A config error is a diagnostic. It never stops a start or a reload.
- A host function that reaches outside Lua checks the caller's grants in
  `rb-script/src/script/api/access.rs`.
- Run `just types` after a change to the `rb` API, then
  `lua-language-server --check .` from the root.

Operating systems:

- A call Linux and macOS spell differently goes in `rb-sys`, named for the
  question it answers. Add no new `cfg(target_os)` or `/proc` path to a
  caller, except for code only one system can run.
- A function that may be unable to tell returns `io::Result`, never a `bool`
  that hides it. The caller decides what an unknown means.

## Commands

```sh
just build -p rustbucket   # build what you run
just run                   # daemon + TUI on a data dir of this worktree
just test -p <crate> <filter>   # the tests you are working on
just test -p <crate>       # one crate's tests
just clippy                # all targets, warnings denied
just gate                  # lint, clippy, every test, leak check: takes minutes
just sweep                 # drop stale build output
just hooks                 # once per clone: fmt on commit, fmt and clippy on push
```

- While you work, run the tests you need with a filter. Before you commit, run
  the tests of the crates you changed: the git hooks never run tests.
- A change is done when `just gate` passes once at the end and you have looked
  at any UI change in `rb-harness`.
- `main` is protected. Work on a branch and open a merge request on GitLab,
  which squashes it.
- Each worktree builds into its own `target/`. Never set `CARGO_TARGET_DIR`:
  worktrees that share one overwrite each other's artifacts.
- `just` runs cargo through `scripts/cargo`, which queues builds machine-wide
  and removes a test run's temp files. Run tests through it.
- A feature only a dev-dependency turns on builds its crates twice. Enable it
  in the workspace table instead.
- Never run `rustbucket server restart` or `rustbucket update` from a shell
  tool. A self-dev session reloads with `selfdev_reload`.

## UI changes

Check a UI change on screen with `rb-harness`, not a terminal or tmux. It runs
the real engine with a scripted model on a private `/tmp`, and never reads
your config or state. `rb-harness --help` lists the verbs.

```sh
cargo build -p rb-harness
H=target/debug/rb-harness
$H start --headless --size 120x36
$H prompt 'Move the session index somewhere durable.'
$H say 'Going with SQLite.'
$H screen
$H snapshot shots/x-dark-120.png
$H stop
```

Attach screenshots to the merge request: `wait --toasts` first, then a
`snapshot` at 120 and 72 columns on a dark and a light theme. Look at each
one, then run `scripts/mr-upload.sh shots/*.png` and paste the lines it
prints. `just record-tui` records motion.

## Test Conventions

A test is deterministic and leaves nothing behind. It passes as root and as a
normal user, on a busy machine and in any order.

- Test at the cheapest level that shows the behavior: unit, then engine, then
  e2e. An e2e test covers wiring only.
- Cases that differ by a literal are one table-driven test.
- Wait on a signal, never on the clock: no sleeps, no `Instant::now`. Use
  `start_paused` for timers, and `HANG_LIMIT` only as a backstop.
- A test that needs a host tool fails without it. It never skips.
- Make directories with `rb_testing::TestDir`, or `tempfile` in a crate that
  does not link `rb-testing`. A test that runs an engine uses `scratch_dir()`,
  because engine tasks outlive the test body.
- Integration tests go in the crate's one test binary (`tests/it`, or
  `tests/e2e` in `rustbucket`). Add another only for a test that needs its
  own process.

Clippy and `scripts/test-lint.sh` enforce most of this. The script's header
says how to mark a site that is right for good. Never add a `ratchet:` reason
or raise the baseline.
