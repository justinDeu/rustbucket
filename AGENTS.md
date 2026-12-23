# AGENTS.md

This file orients anyone, human or AI agent, working on Rustbucket.

## What Rustbucket Is

An open-source, daemon-first, extensible agentic coding harness written in
Rust. Think "Neovim for coding agents": a powerful core with opinionated
defaults that are just scripts you can replace.

## Quick Reference

- Language: Rust, a Cargo workspace of crates under `crates/`
- Runtime: tokio async
- TUI: ratatui + crossterm
- IPC: Unix socket, newline-delimited JSON (protocol 4). A client opens with
  `Hello` and the daemon answers `Welcome`. Requests and replies then carry
  ids. A session's stream is one `stream` header per attach, then short event
  lines that `rb_ipc::stream::Resolver` makes whole. An open, an attach and a
  rewind send the transcript's newest messages, and `LoadTranscript` pages in
  the rest (`rb_engine::session_ops::transcript`).
- Config: Lua only, in the Neovim style. Each VM loads the runtime, then the
  user's `~/.config/rustbucket/init.lua`, then a trusted project's
  `.rustbucket/init.lua` and `.rustbucket/init.local.lua`, then the `after/` files. The
  values the UI saves (`/settings`, `/theme`, the model picker) go to the config dir's
  `settings.json`, which the daemon writes and both loaders apply right after the user's
  `init.lua` (`rb_lua::settings`), so they win over it. A broken
  file raises a diagnostic and the rest still loads. `RUSTBUCKET_DATA_DIR`, `RUSTBUCKET_CONFIG_DIR` and
  `RUSTBUCKET_CACHE_DIR` move the three directories.
- Extension language: Lua (mlua, Lua 5.4). The daemon and the TUI each host
  a VM. Defaults ship as the runtime in `runtime/`, embedded in the binary,
  always loaded and configured through `rb.opt.<name>`. A file in the config
  dir or a plugin of the same name can replace a component. `plugins/` holds
  three optional plugins, `git`, `dictation` and `vim`, that a spec turns on.
- Binary: `rustbucket`. `rustbucket --version` prints the build identity the
  daemon handshake compares.

## Layout

```
crates/
  rb-schema     data types every crate shares (serde only): transcript,
                session record, hook contexts, turn events, timestamps
                (`time`), the few IPC DTOs lower crates name (`ipc/`: turn
                and MCP server info, command origin and mentions, notice
                level, development)
  rb-ipc        the socket protocol (serde only): every request and event,
                the handshake, line framing, the session stream
  rb-store      the JSON files in the data dir that several flows change,
                `secrets.json` and `state.json`, under a file lock
                (serde and libc only). The project root rule is
                `rb_tools::workspace::project_root`
  rb-sys        what the operating systems answer differently, one module
                per system (`linux.rs`, `macos.rs`) under one API: the state,
                start and environment of a process, a pinned process to wait
                on and signal (`process`), block-sharing copies and the
                atomic swap of two paths (`fs`). Std and libc only. No other
                crate names a system for these: see OS-specific code below
  rb-providers  the `Provider` trait, drivers (anthropic, openai, openai
                compat), provider kinds, auth, model catalog
  rb-diagrams   local diagram worker, format conversion and fence extraction
  rb-tools      the `Tool` trait and the built-ins (file tools, shell, jobs,
                web_fetch, use_skill), `Exec`, path scope, the permission
                engine (`permissions/`), the JSON Schema subset check
                (`schema_check`), the git state of a directory (`git_status`)
  rb-agent      the turn loop (`turn/`), `ToolExecutor`, prompt assembly,
                compaction, the session log and store, spawn definitions
  rb-lua        the Lua kit both hosts share: sandbox, runtime path,
                JSON conversion, `ApiDoc`
  rb-mcp        MCP servers as tools, prompts and resources
  rb-script     the scripting layer: the daemon's Lua host and the `rb`
                API (`script/`), plugin discovery, trust and resolution
                (`plugins/`), the layered config (`config/`), the command
                registry (`commands/`), the hook adapters (`hooks/`) and the
                admission fence. It declares the host interface the engine
                implements and never names the engine
  rb-engine     `Engine`: sessions, approvals, the provider hub, spawns,
                teams, monitors, the session's hooks, and the implementation
                of rb-script's host interface. Re-exports rb-script's
                modules at their old paths (`rb_engine::script`, `config`,
                `plugins`, `commands`, `hooks`)
  rb-daemon     the socket server over the engine: connections, request
                dispatch
  rb-client     find or start a daemon, connect, send requests, read
                events, `DaemonLink`
  rb-tui        the terminal client: runtime, input, layout, the UI's Lua
                host and the UI's plugin loader (`lua/`)
  rustbucket    the binary: command line, composition root, `run`, `send`,
                `sessions`, `server`
  rb-bundle     the runtime and the in-tree plugins as embedded text (std only),
                for every binary that hosts them
  rb-harness    a test harness for the TUI, never shipped or installed: the
                engine and the TUI in one process, the scripted fake as the
                model, on a private tmpfs
  rb-testing    test support, a dev-dependency only
  rb-sweep      the sweep of the test temp parents (`rb-t<pid>` in the test
                base, `rb-r<pid>` beside a run parent): the owner markers,
                the liveness check and the grace period. Std only, shared
                by `rb-testing`, `rb-script`'s test helpers and
                `rustbucket plugin test`, and mirrored in shell by `scripts/cargo`
  rb-engine-testing
                test helpers over the engine's public API (configs, a
                scripted provider, a live `TestSession`), a dev-dependency of
                `rustbucket` and `rb-daemon` only
```

Dependencies point down this list: `rb-tui` links `rb-client`, `rb-ipc`,
`rb-lua`, `rb-diagrams`, `rb-schema` and `rb-sys`, never providers, tools, agent or engine code.
`rb-daemon` links the engine and never `rb-client`. Only `rb-engine`,
`rb-daemon`, `rb-client`, `rb-tui` and `rustbucket` link `rb-ipc`, so a protocol edit
leaves the providers, tools, agent, MCP, Lua and scripting crates built. A DTO
that `rb-script` or a lower crate names moves to `rb_schema::ipc`, and
`rb-ipc` re-exports it at its old path.
Core crates name no other system. The table in
`crates/rustbucket/tests/e2e/workspace.rs` checks the graph.

## Architecture

The daemon owns all behavior. The TUI is a thin client.

```
TUI  ─── Unix Socket ───  Daemon
(render + input)   NDJSON   (state + logic + LLM calls)
```

**Boundary rule**: behavior goes in the daemon, presentation goes in the
TUI. When in doubt, put it in the daemon. `rustbucket run` and `rustbucket send` are daemon
clients too, with no in-process mode.

## Editor support for Lua

`rustbucket types` writes LuaCATS stubs for `rb.*`, the plugin spec, the spec-file
globals (`describe`, `it`, `rb.test`) and each plugin's options. `just types`
writes them to `target/lua-types`, which git ignores. The committed
`.luarc.json` points lua-language-server at that directory and at `runtime/`
and `plugins/` as workspace code. Run `just types` once and again after a
change to the `rb` API. Check the Lua with `lua-language-server --check .`.
The check takes one path and reads the `.luarc.json` of that path, so
`--check runtime` ignores the repo config and reports every `rb` and `describe`
as undefined.

## Reading

User and design docs are in `docs/`, a local folder that git ignores: it is
not part of the repository, and a checkout without it builds and tests the
same. Where it exists, start with `docs/getting-started.md`,
`docs/configuration.md`, `docs/plugins.md` and `docs/host-api.md`. Docs for
each runtime component are in `runtime/doc/`. The modular starter config the
guide shows is `tests/fixtures/starter/`, and two tests load it.

## Coding Conventions

### Daemon Code

- `Engine` (`crates/rb-engine/src/core.rs`) is the seam. It wires the
  subsystems together and exposes typed methods, one per operation, added as
  `impl Engine` blocks by subject. No string parsing.
- `crates/rb-daemon/src/dispatch.rs` routes each `ClientRequest` into an
  `Engine` method. `connection.rs` owns the handshake and the reply path.
- `crates/rb-ipc/` defines every request and event type.
- State the engine owns never holds a `Weak<Engine>` or `Arc<Engine>`
  directly. It holds a `crate::engine_ref::WeakEngine`, or keeps the value
  behind a trait object. A plain back-reference makes `Engine` contain
  itself, and every future's `Send` proof re-walks the whole engine: one
  such field in `Lifecycle` once tripled rb-engine's compile time. A test in `engine_ref.rs`
  rejects the plain form.
- `Engine` declares `Send` and `Sync` (`core.rs`), so futures that hold it
  stop re-proving both through every field type. `engine_fields_are_send_sync`
  keeps that sound: a new field fails to compile until it is listed there.
- `Engine` is the composition root. A subsystem is a struct in a module of its
  own with private fields, and `Engine` holds it as one field:
  - `providers::Providers` owns the provider registry, registrations and keys,
    the model catalog and each session's provider. Callers ask it
    (`self.providers.selection(id)`) and never lock its state.
  - `sessions::Sessions` owns what is live: each session's record, runtime and
    bus, what opened it, and its mode lock and stamps. Point lookups
    (`self.sessions.runtime(id)`) and the insert and remove methods take and
    drop the lock themselves. A caller that must see a map unchanged across
    several reads holds a `Live` view (`self.sessions.runtimes().await`), a
    read guard. Holding two, take runtimes before buses. The checks that
    need both (`watch_child`) live in `Sessions`.
  - `settings::EngineSettings` owns the settings in effect and their
    pre-Lua baseline. Take a copy (`get`) or read under the lock with a closure
    (`read(|s| s.reasoning_effort)`). The guard never leaves it.
  - `jobs::Monitors` owns the live monitors. Only `jobs/` touches the map.
  - `git_watch::GitWatches` owns each top-level session's read of its working
    directory's git repository (`rb_tools::git_status::read`, two bounded git
    runs through the engine's `Exec`, the repository-program guard always on).
    The result is `StatusSnapshot::git`, sent as a `Status` event when it
    changed. A read follows the open, an attach, a finished tool
    (`StatusTracker::observe`), the end of a turn, `RefreshGitStatus` (the
    terminal regaining focus) and a slow tick while a client is attached. A
    failed read keeps the last state and marks it stale. Sessions share
    their reads: one `Cell` per directory, keyed by the work tree's root once a
    read found it, serves every session in the repository with a run that
    began after the change it needs, and every reading goes to every session
    subscribed. At most `Timings::max_runs` reads run at once, whatever the
    number of repositories. The reviewer's repository facts come from the same
    state.

  A session lives while a client holds it. Its bus counts the holders: every
  attached writer and every hold a `CloseSessionOnDisconnect` connection
  keeps. `Engine::release_client` ends a top-level session on the detach
  that takes the last holder away, connection drop or `DetachSession`; a
  child's bus never does. A daemon that shuts down (a handoff) ends none. A
  client the daemon cut off for not reading, or one that sent `Returning`
  before it execs itself, leaves a return hold (`hold_for_return`, keyed by
  the socket peer's pid). Only a recorded attach of the same process takes
  it over (`claim_return`); a pinned handle (`rb_sys::process::Process`) releases it when the process exits.
  Clients of the requester's own process do not count as another client for
  a resume (`clients_besides`). A second `close_session` of a session that
  is closing waits for the first. A last holder that leaves while a swap fences admission
  ends the session once admission reopens (`Release::Fenced`). The daemon
  after a handoff ends the live sessions no client claimed in
  `RECLAIM_WINDOW` (`close_unclaimed_after`). `close_session` marks the
  session closing (an open, attach or status waits for it, and nothing
  starts a turn in it), cancels its turn, holds the turn slot to the end
  and, last, forgets its inbox (`forget_inbox`: queued input, notes and
  wakes, news epoch), as the teardown of a child whose run ended does.

  The bus also keeps each client's record (`ClientInfo`: id, kind, name, pid,
  attach time, input ownership, focus, whether it is a return hold). A client
  counts once `announce_attached` told the others (`ClientAttached`), and the
  bus tells them when it leaves (`ClientDetached`) or moves its focus
  (`ClientFocused`, set by the daemon when a `WatchChild` view opens or ends,
  live or finished). A listener the engine sets on each top-level bus turns
  attach and detach into the daemon VM's `client.attached` and
  `client.detached`. `SessionLive` and `SessionEnded` go to every top-level
  bus, as the swap and update notices do. `Engine::live_sessions` builds the
  `ListLive` answer, with the run roster nested by `LiveChild::tree`, and
  `rb_ipc::resolve_child` is the one place an `@alias` or `@a/b` address is
  read. `DetachClient` sends the client `Detached` (`tell_detached`), then
  lets go of it as `DetachSession` does. A connection keeps the id of an
  attachment another client detached until it next lets go, so an attach
  checks the bus (`has_client`) before it calls that a duplicate.
  The list an attach answers with is taken and queued under the bus's lock
  (`with_roster`), and every roster change is told under that lock, so a
  client's copy never goes back in time. A child's roster change also sends
  its top-level session the whole roster below it (`push_roster`), so the
  tree holds every depth. A connection's `CloseSessionOnDisconnect` hold is a
  client too (`owner_hold`, `hold_for_owner`), and `DetachClient` lets go of
  it. `SessionBus::leave` is a detach that hands the input to the longest
  attached interactive client when its owner leaves, unless the input is
  reserved for one coming back. `detach` never does: a connection that
  reattaches its own session must claim the input again.

  An operation that needs more than one subsystem, the store or the hooks
  stays an `Engine` method that calls them: `provider_ops.rs`, and
  `session_ops/` for sessions, where `open.rs` is the whole open and resume
  path and `attach.rs`, `close.rs` and `turn.rs` the rest. A file you touch
  names its imports instead of `use crate::*`.
- rb-script against rb-engine: code that reads or runs scripts, resolves
  plugins, parses config or registers commands goes in rb-script, and it
  never names `Engine`. Code that needs the engine's state (sessions,
  approvals, providers, buses) goes in rb-engine. When a binding needs
  something of the engine, it asks through the host interface: a trait
  rb-script declares and rb-engine implements (`script::SessionHost`,
  `script::DaemonSessions`, `script::api::ask::PluginQuestions`,
  `spawn::SpawnBackend`, `hooks::HookBackend`, `admission::Lifecycle`,
  `script::api::tools::declare_host_tools`). Prefer moving plain data down
  over adding a trait method. The host interface is the surface Lua can
  reach. Keep it small and documented in `crates/rb-script/src/lib.rs`.
  `rb_engine::test_api` builds an engine for tests.
- New operations: add a `ClientRequest` variant, add an `Engine` method, wire
  it in `dispatch.rs`, add the TUI-side command in
  `runtime/ui/lua/rb/ui/commands.lua`. A behavior command that a headless
  client should run too is not a request of its own: it is a daemon command
  (see Daemon Commands below).

### TUI Code

- `rb-tui` imports only `rb-client`, `rb-ipc`, `rb-lua`, `rb-diagrams`, `rb-schema` and `rb-sys`.
- Slash commands of the UI are registered in Lua
  (`runtime/ui/lua/rb/ui/commands.lua`) and parsed locally
  (`commands.rs`). The daemon's commands arrive in `CommandList` and are
  registered with `register_daemon_commands` (`runtime/autocomplete.rs`), source
  `skill` or `daemon`, and `execute_command` sends them with `RunCommand`. A
  command of the UI wins a name a daemon command has. A command sends a typed
  IPC request or acts on the UI. It leaves no line in the transcript: its answer is a notice, a
  picker, an overlay or a toast. A structured notice (`docs/ui-api.md`, "Command results") is a
  `command_notice` block that `renderers/command.lua` draws. A command that declares no `args` refuses extra words
  instead of dropping them.
- Keep UI state in `SurfaceState` (`crates/rb-tui/src/state.rs`). The
  daemon's state arrives as a snapshot. Never store behavioral state.
- Check a UI change on screen before review with `rb-harness`, not a
  terminal or tmux. One process hosts the daemon's engine, the TUI linked
  to it over a socket pair, and the `fake` provider scripted through a
  direct handle, so cards, approvals, retries and auto-review verdicts come
  from the real engine. It runs in user, mount and pid namespaces of its
  own with a capped tmpfs over `/tmp` (`--tmp-size`, `--tmp-inodes`), which
  holds its config, state and workspace and is gone when it exits, `kill
  -9` included. It never reads `~/.config/rustbucket` or
  `~/.local/state/rustbucket`. It needs unprivileged user namespaces.

  ```sh
  cargo build -p rb-harness
  H=target/debug/rb-harness
  $H start --headless --size 120x36       # --theme T, --mode auto
  $H prompt 'Move the session index somewhere durable.'
  $H ask @questions.json                  # the ask tool's input
  $H key down enter                       # bare key names: enter, C-c, S-Tab
  $H type a long answer
  $H screen --region question             # --styles for colors
  $H say 'Going with SQLite.'
  $H stop
  ```

  `start` alone runs the TUI in this terminal; verbs from another shell
  drive it meanwhile. With no `--name`, a harness belongs to the checkout
  you run it in (the nearest directory up with a `.git`): `start` and every
  verb from that checkout find it, and a harness started elsewhere refuses
  them, so two agents in two worktrees never share one. Pass the same
  `--name N` to `start` and to each verb for more than one harness in a
  checkout. Verbs that script the model, each queued and taking
  a turn if none runs (`--prompt` names the message that starts it):
  `prompt <text>` (a real user message), `say <text> [--stream] [--partial]`
  (a partial reply keeps the request open for the next packet),
  `think <text> [--stream]`, `tool <name> <json|@file> [--then <text>]`,
  `ask <json|@file>`, `approve <tool> <json|@file>` (the model calls the
  tool; the gate makes the card, so pick a mode that asks), `retry
  <status|reset> [--times n] [--retry-after s]`, `job <command>` (a real
  background shell job) and `review <allow|deny|defer> <reason>` (the auto
  reviewer's next verdict) or `review fail <status|reset> [--times n]
  [--retry-after s]` (its next requests fail). `file <path> <text|@file>` writes into the
  workspace. UI verbs: `type`, `key`, `paste`, `cmd <line>` (type, then
  Enter), `resize 72x26`, `theme <name>`, `wait [ms]` (bare: until the
  engine rests; `--toasts` then also until no toast is up, such as the one
  every start shows), `screen [--styles] [--region id]`, `state`,
  `snapshot <file.svg|png>` and `stop`. The engine rests when the UI has
  every reply and event it was sent and the turn is over, waits for the
  script, waits out a retry or waits on the user. An action prints
  nothing and returns once the engine rests, or after 10 s (30 s for a
  model verb) while a tool runs; a failed verb says why and the harness
  goes on. Snapshots are written, and `@file` content is read, where you
  run the verb; only `ask`, `approve`, `tool`, `file` and `paste` read
  `@file`, so `type @src/ma` types a mention. A headless harness ends on `stop` or
  after 30 idle minutes. Not covered: the terminal's key encoding (except
  in terminal mode) and the daemon's socket.
- For motion and graphics, `just record-tui` records a scripted reply in
  Ghostty and Kitty. See the README for the scroll scene and custom scripts.
- Attach screenshots of a UI change to its merge request:
  1. `start --headless`, `wait --toasts`, then the verbs that reach the
     state, and `screen` to check it.
  2. `snapshot` it at two widths and on two themes: `theme rustbucket`,
     `resize 120x36`, `snapshot shots/x-dark-120.png`, `resize 72x26`,
     `snapshot shots/x-dark-72.png`, then the same after `theme github-light`.
  3. Look at every picture before you post it.
  4. `scripts/mr-upload.sh shots/*.png` uploads them to the project and
     prints a Markdown line for each. Put those lines in the merge request's
     description (`glab mr update <n> --description ...`).
  5. `stop`.

### Daemon Commands

`crates/rb-script/src/commands/` is the one list of what a client can run:
`ListCommands` answers it and `RunCommand` runs an entry.

- `registry.rs` holds what scripts and plugin files register (`rb.commands`
  in `script/api/commands.rs`, `commands/*.md` through `markdown.rs`).
  `catalog.rs` merges it with the built-ins (`compact`), the skills on disk
  and the prompts of the session's MCP servers, each time a client asks.
  Precedence on one full name: registered, built-in, skill, MCP prompt. A
  plugin's name is `<plugin>:<name>` and answers to its short name when
  exactly one command has it.
- `Engine::run_command` returns a `CommandEnd`: done, or a turn for the
  caller to run in the slot it holds. The daemon (`run_command` in
  `crates/rb-daemon/src/attach.rs`) claims the session's turn slot first, so
  a command never races a turn, `CancelTurn` stops it, and a command that asks
  for no turn frees the slot with `TurnRunner::release`.
- A Lua command runs as a callback on the session VM's actor
  (`CommandsApi::run`). `ctx.reply` goes out at once as `CommandReply`. What
  `ctx.submit`, `ctx.inject` and `ctx.set_title` ask for is applied after `run`
  returns without an error.
- Skill directories a script adds (`rb.skills.register_root`) join
  `SkillRoots::registered`. The loader hands the final list to
  `SessionPlugins::with_set`, so `use_skill` and the commands see the same
  skills.
- A plugin's `agents/*.md` and `commands/*.md` load in `load_declared`
  (`script/loader.rs`) before its scripts run. `rb.agents.load_markdown` and
  the file loader share `rb_agent::agents::parse_agent_markdown`.

### Provider Code

- Implement the `Provider` trait (`rb-providers`). A provider entry names a
  kind in `ProviderKinds` that builds its driver, so most backends are
  config, registered from `init.lua` with `rb.providers.register`.
- OpenAI-compatible covers most backends. Anthropic is a separate driver.

### Tool Code

- Implement the `Tool` trait.
- Tools are registered per session by the engine (`Engine::session_tools`
  adds the spawn, monitor and job tools). Tools a script or a plugin's
  `tools/*.json` defined join them: see Lua Tools below.
- Permission checks happen before tool execution, not inside tools.
- One execution path: every call to a registered tool runs through
  `ToolExecutor::run_call` (`crates/rb-agent/src/executor.rs`), whether the permission
  engine allowed it or the user approved it. That is where the `tool.call` and
  `tool.result` hooks fire, the cancel token is watched, output is capped, and the
  `tool_result` is recorded. Never call `tool.run` from a turn path.
- Tools served over MCP (`rustbucket mcp serve`, `crates/rb-mcp/src/server/`) take the
  same path: `Engine::call_served_tool` (`crates/rb-engine/src/mcp/host.rs`)
  judges the call with `ToolExecutor::judge` and runs it with
  `ToolExecutor::run_detached`, so the gate, the hooks and the cap apply. A
  call that asks is held in the MCP request as a `BatchApprovalRequested`
  item marked `served`, shown to the session's attached clients. No turn
  pauses, and the answer goes to the waiting call, not to `pending_approvals`.
  A served item adds to the cards a client shows, while a turn's batch
  replaces only the turn's cards (`merge_approvals` in `rb-client`). An attach
  that did not replay the stream is sent the items still waiting
  (`Engine::served_approvals_event`). A served call has no `JobManager`, and
  the background spawn family, the monitors and the job tools are not served:
  what they start would report to a model that never asked for it.
- A tool that can run long, or that reads outside the workspace, reads the
  cancel token (`ToolContext::cancel`) and the extra read roots
  (`ToolContext::roots`) from the context `run` receives. On cancel it stops
  and returns what it has.
- Every process the engine starts for a session goes through one `Exec`
  (`rb_tools::exec`): the `shell` tool, background jobs, monitor checks,
  command hooks (including those a script registers), stdio MCP servers and
  their `headersHelper` commands, and `web_fetch`'s page converter
  (`ExecPurpose::Helper`). A `ProcessSpec` says what to run, where, with
  which environment and why (`ExecPurpose`). An `ExecBackend` starts it. The
  production Linux host injects a bounded helper supervisor from its current
  `rustbucket` executable: it owns the target's process group and a daemon-held lease,
  so daemon SIGKILL kills ordinary same-group descendants too. Library tests
  and non-Linux hosts retain `LocalBackend`, with its explicit weaker fallback.
  The `ExecWrapper` chain rewrites the spec first: a
  sandbox launcher is a wrapper. The host sets it with `EngineBuilder::exec`.
  The executor hands a call the session's `Exec` as `ToolContext::exec`.
  Never call `Command::new` for a process a tool call, hook, monitor or MCP
  server causes. Two kinds stay outside on purpose: a provider's credential
  command (`rb-providers` does not link `rb-tools`, and the comment on
  `run_command` there says where to route it) and the daemon's own probes: for
  the prompt's environment block (`uname`, `date`, `git rev-parse`) and for a
  session's git state (`git_watch`, which goes through the engine's `Exec` but
  not the session's, since sessions in one repository share each read, and
  takes `GIT_DIR`, `GIT_WORK_TREE`, `GIT_CONFIG*` and the like out of its
  environment).
  `shell_spec` is the `sh -lc` command line, with a non-interactive
  environment (`PAGER=cat`, `GIT_PAGER=cat`, `MANPAGER=cat`, `EDITOR`, `VISUAL`
  and `GIT_EDITOR` set to `true`, `GIT_TERMINAL_PROMPT=0`) that replaces the
  daemon's own.
- Live output and background jobs: the executor gives every call a
  `ToolContext` with the session id, a sink for live output and, in its
  `ToolState`, the `JobsHandle` (the daemon's `JobManager` and the session's
  log directory) of a top-level session. A child agent has none. `shell`
  streams what a foreground command writes as coalesced `ToolOutputDelta`
  events (`crates/rb-tools/src/live_output.rs`: at most one per 80 ms, newest bytes win), for
  display only. The model gets the same result as before. `workdir` runs the
  command in a directory inside the working directory or a workspace root, and
  is refused outside them. A call whose `workdir` is not the working directory
  is tagged `shell.workdir` and no command classifier judges it, so plan mode
  never runs it: the same words run another repository's configuration.
  `run_in_background` and a shell that exits leaving
  processes behind end as a job (`crates/rb-tools/src/jobs.rs`): its own process group,
  merged output in `<spill dir>/jobs/<id>.log` (readable with `read_file`),
  limits on running jobs and log size. `JobInfo` carries the directory the job
  started in (`cwd`). A background job has no time limit of its own and
  `timeout_secs` does not apply to it, so a client shows the time a job has
  taken and never a time left. A command still running at its timeout
  is killed, jobs or not: the timeout is what bounds a hung command. A job
  runs until its whole group is gone
  and dies with its session (which ends when its last client leaves it),
  with the daemon, and when no client is connected to the daemon at all
  (after a 15 s grace). SIGTERM, then SIGKILL. The last case can leave a
  session open (one a swap carried over, or one held for a client that is
  coming back), so the job's notice waits for its next turn without waking
  it.
  Its end queues a `JobNotice` on the monitor wake queue. The running turn
  takes it with its next provider request, an idle session is woken with it, and
  `JobManager::claim_notice` lets exactly one of them deliver it. A turn
  blocked in `wait` ends for it too (reason `notice`), so a job's end
  never waits out the wait's timeout. A tool result
  that already reported the end (`job_output`, `job_kill`) acknowledges the
  notice instead, and a wait then hears nothing of it: it looks at the
  claim (`Claim::is_pending`) and never takes it. The permission engine judges a background command as the
  shell command it is: `run_in_background` is not one of its facts. The job
  tools are not built-ins: the engine registers `job_output` and `job_kill`
  for a top-level session beside the spawn and monitor tools
  (`Engine::session_tools`), so a run that cannot start jobs does not list them.
- Library code that a hostile input can make slow or large does not run in
  the daemon. `web_fetch` converts a web page in a helper process: the host
  names the command (`rustbucket convert-html`) as an `HtmlHelper` in the call's
  `ToolState`, the helper limits its own address space and CPU, and the tool
  reads at most 1 MiB from it and kills it after 10 s. When there is no
  helper or it fails, the tool reads the page with its own one-pass plain-text
  extraction and says so. Do not cap one input shape at a time.
- Every `tool_use` gets exactly one `tool_result`. A call that never ran
  (cancel, denial, daemon restart) gets an error result saying why.
  `session::transcript::answer_open_tool_calls` repairs a transcript that
  lost one, on session load and before each provider request.
- File tools (`crates/rb-tools/src/{read_file,edit_file,write_file}.rs`):
  `read_file` numbers every line (`N<tab>text`), stops at 2000 lines or 50 KB
  and ends a partial read with the range shown, the total and the next
  offset. `edit_file` needs no earlier read. It replaces exact text (unique
  unless `replace_all`) or applies an `edits` list in order, all or nothing.
  A file that changed since the session read it is refused when the match no
  longer holds. Otherwise the edit applies and the result says the file had
  other changes. `write_file` overwrites an existing file only after
  `read_file` read it in this session and only while it is unchanged. The read cache records,
  per file, when it was read or written, the modification time, the length and
  the SHA-256 of the content (`ReadRecord`), which the tools compare and
  `rb.session.read_files` shows. Edits
  and writes put a `FileDiff` in `ToolOutput.display` for the transcript
  card. The approval card for an edit counts the lines of its `edits` list.
- Path boundary: file tools (`read_file`, `edit_file`, `write_file`, `grep`,
  `glob`) resolve paths, relative or absolute, against the session cwd and
  accept a path only inside the cwd or a workspace root, checked on canonical
  paths (`crates/rb-tools/src/scope.rs`). Roots live in `SessionRecord::workspace_roots`
  and come from `--add-dir`, `/add-dir`, the `add_dirs` config key and
  approvals. A root is read-only or read and write: approving a read
  outside the workspace adds a read root, a write adds a read and write
  root. A path outside every root raises a second permission request, apart
  from the tool's own (tool `path_scope`, category `category.path_scope`,
  tags `access.read` / `access.write` / `via.<tool>`), built in
  `crates/rb-tools/src/permissions/path_scope.rs`. A standing allow for a tool never covers it. The
  answers are once, session (adds a root), and project (also persists a
  directory allow). The executor (`ToolExecutor::run_tool`) hands the tool the
  directories the gate settled for the call (`settled`: the ones the policy
  allowed plus the ones the user approved) and no others. It never works the
  needs out again, because the filesystem may have changed since the gate
  looked, and a directory nobody was asked about must not open. The session's own spilled tool output under
  `<session directory>/tool_outputs/` is always readable (see Sessions on disk). The `shell` tool is
  intentionally not path-confined. It runs arbitrary commands and is governed
  by the permission and approval layer, not path checks (static path-checking
  of shell commands is unreliable). Treat the file-tool boundary as an
  accident guardrail, not a security sandbox. Real shell confinement needs
  OS-level sandboxing.
- Read-only shell commands: `plan` mode runs a shell command only when the
  catalog (`runtime/permissions/lua/rb/permissions/read_only_shell.lua`) proves it
  read-only, on any path. `cat ~/.local/state/rustbucket/secrets.json` or
  `cat /etc/passwd` is read-only and runs silently in plan mode, while
  `read_file`, `grep` and `glob` reject paths outside the cwd. Scoping reads is
  a separate decision that is not made yet. `regular` mode never consults the
  catalog: it asks before every shell call. The catalog is an allowlist, so
  when in doubt a command stays out. `cd`, `cargo`, `rustc`, `node` and
  `python` have no entry: `cd` runs the rest of a line under another
  directory's git config, and a tracked `.cargo/config.toml`,
  `rust-toolchain.toml`, `package.json` or `.python-version` can name a
  program they run. Options that run a program or write a file are denied by
  name (`deny_args`) or by the text inside a value (`deny_text`): signature
  checks run gpg, so `--show-signature`, `%G` placeholders and `signature`
  atoms are refused on the git entries. One exception is accepted because
  arguments cannot show it: git runs what the open repository names (diff,
  textconv and filter drivers, `core.fsmonitor`, `gpg.program`) and, in a
  partial clone, fetches missing objects from its remote.

### Runtime and Bundled Plugin Code

The Lua that ships with the binary lives in two places. `runtime/` holds the
runtime components, one directory per component, docs in `runtime/doc/`:
`agents`, `permissions`, `prompt`, `providers`, `reminders`, `todo`, `ui`, `msg`,
`themes`, `usage-status`, `teams-ui`, `update-ui`, `selfdev`, `health`, `format`,
`export`, `kit`, `rustbucket` (skills about rustbucket itself) and `util`. They always load and take options as
`rb.opt.<name>`. `plugins/` holds the optional `git`, `dictation` and `vim` plugins
(`docs/plugins.md` has the layout and the load order). Module names are
stable: a user's `require("rb.permissions.modes")` or
`require("rb.ui.markdown")` keeps working, and a file of the same module path
in the config directory replaces it.

- `crates/rb-bundle/build.rs` writes a table of every file under `runtime/` and
  `plugins/` (but a plugin's `tests/`) into `OUT_DIR`, `rb_bundle::FILES` includes it and
  `crates/rustbucket/src/bundle.rs` re-exports
  it. The daemon takes it through `EngineBuilder::bundle` and the TUI through
  `TuiStartArgs::bundle`. Nothing is written to disk at run time.
  `runtime/doc/*.md` goes to a table of its own (`bundle::DOCS`), which
  `rustbucket doc` prints with the bundled plugins' docs and any shipped file
  (`crates/rustbucket/src/cmd/doc.rs`).
- Tests do not embed. Engine tests give the builder
  `rb_engine_testing::bundled_plugins()`, which reads `plugins/` from the
  repository, and `LuaHost::load_bundled` and `UiLuaHost::load_stdlib` load
  them into a bare host. Edit a file under `plugins/` and rerun the test.
- A session loads in `rb_engine::script::loader` (`load`), in the order of
  `docs/configuration.md#load-order`: discover the plugins, run the user's
  `init.lua` and then the project's files, resolve the spec
  (`rb.plugins.setup`, which mirrors lazy.nvim), run each spec `init`, then
  each plugin's `plugin/*.lua` and its one `config` function, then the
  `after/` files, then apply the `rb.opt` patches. The UI does the same in
  `rb_tui::lua::plugins`. `rb.plugin.*` is in `crates/rb-lua/src/plugin_api.rs`.
- Errors follow Neovim. A file that raises stops at the failing line, and a
  diagnostic names it. Everything else loads, and the VM is used. `rustbucket health`
  and the session's notices show the diagnostics. Do not add a path where a
  config error stops a start or a reload.
- A reload is a fresh start. `/reload` builds the VM again, swaps it even
  when it carries diagnostics, and other sessions follow. The UI has no
  reload: a change to the UI's Lua needs a client restart.
- A host that runs no engine takes the shipped policy from
  `rb_engine::script::load_policy(roots)`.
- A new shipped plugin is a directory with a `plugin.json`. A name another
  module requires stays. A rename changes the Lua, the tests and `docs/` in
  the same commit, with no alias.
- Model-visible text a plugin adds has a test that pins its exact bytes.
- A bundled handler of a per-call event (`tool.*`, `message.added`) says
  what it needs: `match` for the tools it cares about, `fields` for the
  parts of the context it reads. Every call it skips is one Lua round trip
  saved on every user's tool calls (`reminders` `nested.lua`).

### Lua Session API

- `rb.session` and `rb.inject` (`crates/rb-script/src/script/api/{session,inject}.rs`)
  act on the callback's session: `rb_lua::actor::current_session`, never the
  VM's. They reach the engine through `script::SessionHost`
  (`script/api/host.rs`), which `Engine::bind_session_api`
  (`crates/rb-engine/src/session_api.rs`) gives every session VM it builds
  (open, reload, dead-VM replacement). Calls that touch entries and state
  are plain functions on the store's live state, so they never wait for the
  record a turn holds. `read_files`, `set_title` and `rewind` wait, and run
  their engine work on the daemon's runtime, not the VM's thread.
- Entries and state belong to the effective owner of the call
  (`rb_lua::attribution::effective`): `plugin:<name>`, `user` or `project`.
  `state.set` coalesces per key per message (`LiveSession::set_state`) and
  stores `__state` entries, a kind `append` refuses. `root = true` goes to
  `SessionStore::root_session`, from the parents the store has seen.
- `rb.session.rewind(n)` keeps the first `n` messages and is refused unless
  the callback is `user_started` (`rb_lua::actor::Callback::user_started`).
  A hook never is. A command or RPC runner sets it when it starts the
  callback. The cut is `Engine::rewind_to_count`, the engine's own rewind.
- `rb.inject.queue` parses the note strictly, queues it with the owner as
  its source and, with `wake`, schedules the session. A plugin may not
  wake until the wake grant exists.
- `rb.session.read_files` shows the session's read cache
  (`rb_tools::ReadRecord`: `read_at`, `mtime`, `bytes`, `sha256`).

### Hook Code

Hooks live in `crates/rb-script/src/hooks/` (`DataHook`, filters, returns,
command hooks) and `script/hooks.rs` (`rb.on`, the Lua backend).

- A context goes to a handler in three steps (`hooks/ctx.rs`). The filter
  reads `tool`, `agent`, `mode` and `session_id` from the Rust value through
  `Project`, which skips every other field unserialized. A handler that
  passes gets a `HookCtx`: one owned copy of the context per event, shared by
  the handlers of one dispatch (`HookTable::bus_for_one_event`,
  `SharedCtx`). The Lua backend converts it to a table on the VM's thread
  with `rb_lua::json::ser_to_lua`, with no `serde_json::Value` in between.
  Command hooks take `HookCtx::to_json`.
- A handler that changes what the next one sees (`tool.call` rewriting the
  input, `tool.result` patching the result) clears the shared copy
  (`DataHook::changed`). An event whose context the bus starts changing
  between hooks needs the same call.
- `rb.on`'s `fields` option names the top-level fields a handler reads. The
  rest, and their cost, never reach Lua. `event` is always there and the
  filter still reads the whole context.
- What a script sees of a context is pinned in `hooks/lua_view_tests.rs`:
  `null` against absent, `[]` against `{}`, integer against float, numbers
  past `i64` and 2^53. The direct conversion agrees with the JSON path only
  for string map keys and finite floats: a context type that breaks either
  gets its case beside the existing ones there.
- Answers still come back through `rb_lua::json::from_lua` and a
  `serde_json::Value`: `returns.rs` and the authority filter read them
  leniently, and the answers are small.

### Lua Host API

`rb.env`, `path`, `text`, `fs`, `store`, `process`, `http`, `async`, `timer`,
`notify`, `model`, `exec` and `spawn` live one namespace per file in
`crates/rb-script/src/script/api/`, with the reference in `docs/host-api.md`.

- A plugin's call is checked at call time in `access.rs` against the manifest
  of the effective owner, and of the plugin whose root started it when they
  differ. User, project and host calls pass. Scopes are resolved through `..`
  and symlinks (`realpath`) before they are compared. A new function that
  reaches outside Lua goes through one of `check_fs`, `check_process`,
  `net_policy`, `env_visible` or `check_switch`.
- `HostContext` (`context.rs`) tells the bindings the data, config and home
  directories, the session's directory and the top-level session. The loader
  sets it from `SessionPlugins::context` before any script runs.
- A waiting function is built with `rb_lua::actor::waiting_function`, and the
  operation it starts runs on the actor's runtime. A binding that must be
  killed when its callback ends (a process, a child agent) holds a
  `CancellationToken` guard in the future it returns: the future is dropped
  when the scope ends. A task or timer is an actor callback started with
  `ActorLink::start`, with the root and session of its creator.
- Every process starts through the session's `Exec`. `rb.exec` wrappers are
  one `ExecWrapper` (`ExecApi::wrapper`) that sits in every session `Exec`:
  `Engine::session_exec`, the command hooks (`SessionRuntime::with_hooks`),
  stdio MCP servers and `LuaHost::set_exec`. It calls Lua under 100 ms and
  fails closed.
- Spawn backends are `LuaBackend`s (`api/spawn.rs`) behind the engine's
  `SpawnBackend` seam. `Engine::choose_backend` picks the call's backend, then
  the agent's (`AgentsApi::backend_of`), then the script default, then the
  host's. `rb.spawn.run` and `rb.model.complete` never wait for the session's
  record, which the turn that runs the callback holds (`plugin_calls.rs`).
- The registries of tools, exec wrappers and spawn backends freeze at the end
  of the load (`LuaHost::freeze_registries`), which then starts the timers the
  files made.

### Lua Tools

`rb.tools` (`crates/rb-script/src/script/api/tools.rs`) registers tools in the
session VM, and a plugin's `tools/*.json` registers them from Rust
(`plugins/tools_json.rs`, read by the loader before the plugin's scripts).
Both parse one strict `ToolSpec` (`script/tool_spec.rs`). The user's tool is
in the user layer, a plugin's in the plugin layer, the project's in the
project layer. A name a built-in or a lower layer holds needs `replace = true`,
and a plugin needs the `tool_replace` grant for the name (`GrantState` of the
plugin's `PluginInfo`, which bundled plugins hold implicitly). `default_effect
= "allow"` needs `permission_allow` the same way. The loader freezes the
registry at the end of the load, and the engine adds the tools to each turn's
set with `tools::with_lua_tools`. A script's tool cannot take the name of a
tool every session has: `tools::ENGINE_TOOL_NAMES` and the built-ins are
reserved, and a test keeps the list whole.

- `LuaRunTool` (`script/tool_runner.rs`) calls the Lua function as a callback
  on the VM's actor, under the call's session and the tool's owner as root.
  A wait holds up no other callback. The call is dropped when the turn's
  cancel token fires. The ctx table the function gets must hold nothing that
  outlives the call: it stays in the VM until a collection, and a strong
  handle on the turn's event sender once kept a child agent from finishing.
  `ProcessTool` starts one program through `ToolContext::exec` with purpose
  `Tool`, streaming live output.
- Three failures in a row (a raise, a timeout, a bad return) make a tool
  answer every later call with a fixed error, with its definition still in
  the request, so the prompt prefix does not change.
- `Tool::validate_input` runs before the gate in `batch.rs`,
  `ToolExecutor::judge` and `rejudge`. Only tools that define a schema
  implement it, through `rb_tools::schema_check` (the subset is in its module
  comment). `Tool::normalize_input` fills defaults and makes whole floats integers. Built-ins keep their own
  input handling.
- `Tool::descriptor_for` gives the gate and the hooks a descriptor made for
  the call: a process tool whose `args` is a Lua function returns the one
  with the program and the arguments the function made. `run` makes them again
  and refuses the call when they differ. The descriptor's
  `PermissionParamSpec::{Process, Tags, DefaultEffect}` become command facts,
  tags and the tool's own default in `build_permission_request` and the gate
  (`PermissionEngine::check` applies a declared default only when no rule
  matched).

### The Daemon VM

- The engine holds one Lua VM of its own, `script::daemon_vm::DaemonVm`,
  built by `EngineBuilder::build` and by `Engine::reload_daemon_scripts`
  (`ReloadDaemonScripts`, `rustbucket server reload`). Boot builds it and no other VM:
  the providers, `default_model` and `small_model` come from it
  (`script::provider_load::ProviderLoad`). A test that counts VMs reads
  `script::vms_built`.
- It loads through `script::loader` with `LoadPlan::kind` set to
  `VmKind::Daemon`: `plugin/` halves and the setups of plugins with no
  `service/` half in scratch mode (`LuaHost::set_scratch`, `rb.vm.scratch`),
  then `service/` halves, the user's `init.lua` (never a project's), setup,
  `after/plugin`, `after/service`, `after/init.lua`, and
  `LuaHost::freeze_scratch`, which empties the permission and agent
  registries and makes `rb.permissions`, `rb.agents`, `rb.team_template` and
  `rb.pipeline` raise. Add a session-only namespace to
  `SCRATCH_NAMESPACES` in `script/mod.rs` when it lands. A `plugin/` half's
  failure in scratch mode is a debug line, not a diagnostic.
- Daemon events are `rb_schema::hook::DaemonEvent`, all passive. Fire one
  with `Engine::fire_daemon` (`crates/rb-engine/src/daemon_events.rs`), from
  the place the thing happens: `announce_session_opened` and
  `announce_session_closed` (also for children, in `spawn/backend.rs`),
  `announce_session_deleted` (`delete_session`), `announce_approval_pending`
  (`register_asks` and the served approvals of `mcp/host.rs`),
  `announce_turn_finished` (`TurnRunner::run`, once a turn is over), and
  `announce_daemon_start` and `announce_daemon_stop` from the socket server.
  A handler registers with `rb.on`: in the daemon VM a daemon event name
  goes to `HooksApi::daemon`, a session event name is accepted and dropped.
- `clients` is `SessionBus::interactive_clients`: the writers attached with a
  `ClientKind` that is not `Headless`. A connection says its kind in
  `Hello::client_kind` (`rustbucket run` is `Headless`, the TUI `Tui`, anything else
  `Client`), and the engine takes it as the origin of the sessions it opens
  (`OpenOptions::origin`). Attach through `attach_writer_as` and
  `subscribe_as`.
- `rb.sessions` (`script/api/sessions.rs`) reaches the engine through
  `script::DaemonSessions`, bound at boot and again for a reloaded VM.
- A reload builds beside the old VM, swaps it whatever
  `DaemonVm::problems` holds (only a VM that cannot be built keeps the old
  one). It then swaps the provider base and the model catalog
  (`Providers::replace_declared`) and builds each session's provider again.
  `Engine::model_catalog()` returns the current catalog, so hold it for one
  piece of work.

### Skill Code

- Skills live as `SKILL.md` files under `~/.config/rustbucket/skills/<name>/`
  (global) or `.rustbucket/skills/<name>/` (project-level, shadows global by name).
  A plugin's `skills/` directory adds skills named `<plugin>:<name>`, which
  shadow nothing. The short name finds one when no user or project skill has
  it and exactly one plugin does. A runtime component's or bundled plugin's
  skills are read from the binary when the set resolves
  (`SkillSource::Embedded`, `plugins/components.rs`) and rank lowest: a bare
  user, project or registered skill of the same short name hides them
  (`PluginSkills::shipped`). `rustbucket:configure` is one: every Lua example
  in a shipped `SKILL.md` must appear verbatim in a spec of its component,
  which runs it (`bundle.rs` checks). A session's roots live in
  `SessionPlugins::skill_roots` and in its tool state. See `docs/plugins.md`.
- Each `SKILL.md` has YAML frontmatter (`name`, `description`,
  `user-invocable`, `allowed-tools`, `triggers`, `argument-hint`) and a
  markdown body that contains the skill's instructions.
- Users invoke skills explicitly via `/name args` in the TUI, which sends
  `RunCommand`. The daemon expands `$ARGUMENTS` and `$1`..`$N` in the body and
  sends the expanded prompt as a user turn.
- The **auto-skill-use** feature exposes a `use_skill` tool that the model
  can call on its own initiative to discover and load skills during a turn,
  without the user having to invoke them. See `crates/rb-tools/src/use_skill.rs`.

#### Auto-Skill-Use (`use_skill` tool)

The model calls `use_skill` with no arguments to list skills, or with
`{ "skill": "name", "args": "optional args" }` to load one. A load discovers
the skill (global and project `.rustbucket/skills`), expands
`$ARGUMENTS` and `$1`..`$N` in the body and returns the full instructions as
the tool result.

- A skill loads once per session. A second call returns "already loaded".
  `list` mode is never deduplicated.
- A per-session cap stops runaway loading. The default is 16, set by
  `rb.opt.tools` (`use_skill.max_loaded`).
- Every load is logged with `tracing::info!` (skill name and body size). The
  tool result shows in the transcript like any other tool output.

### Prompt Code

- The system prompt is an ordered list of named sections with owners
  (`rb_schema::registry::Origin`), assembled in `crates/rb-agent/src/prompt/`
  (`assemble.rs`) into three bands, one system block each, most stable first:
  `role`, `context` (the instruction files, `core.instructions`), `env`
  (`core.env`). An empty band gets no block.
- The prompt's text is the runtime's `prompt` component (`runtime/prompt/`):
  the `core.base.*` sections, `core.subagent`, `core.reminders`, the
  rendering of `core.instructions` and `core.env`, and `core.compact`, which
  it defines through `rb.prompt.core`. Each text is a file in
  `runtime/prompt/prompts/`, which `rb-agent` embeds as the built-in copy.
  It stands in, with an error, for every core section when the component
  defined no `core.base.*` section, for each one the runtime's copy left out
  (`PromptPlan::fills_in`), and for one whose runtime builder failed or
  timed out (`PromptSnapshot::fallbacks`, a notice per assembly). Rust keeps the bands, the walk and its
  trust boundary, and the env probes, and hands their results to the
  builders (`CoreFacts`). With the default config the assembled prompt is
  byte-identical to `crates/rb-engine/src/tests/testdata/prompt_golden.txt`.
  A change to it is a cache break for every user, so bless the golden only
  on purpose (`RB_BLESS_PROMPT=1`). A `SYSTEM.md` is the user's (or
  a trusted project's) replacement of `core.base` and `APPEND_SYSTEM.md` the
  section `user.append`. Each file is looked up in the project's `.rustbucket/` first,
  then in the config dir.
- A child agent's role band is its own prompt (`core.agent`), then
  `runtime/prompt/prompts/subagent.md` (`core.subagent`). `rustbucket run --agent
  <name> --child` gives a run that shape. A top-level session running as an
  agent (`--agent`) takes the agent's prompt in place of `core.base`, without
  the contract. Every shape ends its role band with `core.reminders`.
- Sections from scripts and data: `rb.prompt` (`crates/rb-script/src/script/api/prompt.rs`)
  and a plugin's `prompts/*.md` fill a registry that freezes at the end of the
  load into a `PromptPlan`. Plugins add only the ids `prompt.sections`
  declares. Replacing and removing need the user's files or an approved
  `prompt_replace` grant naming the section and a fixed file. No grant covers
  `sections::PROTECTED` (`core.instructions`). Plugin text is wrapped in `<plugin-section>` with
  harness tags escaped.
- Instruction files go to every agent: `AGENTS.md` from the config dir,
  then `AGENTS.md` (or `CLAUDE.md` when a directory has none) from each
  directory between the filesystem root and the session cwd, closest last.
  Files are capped at 32 KiB each and 64 KiB in total by default
  (`rb.opt.prompt.instructions`, bounded in Rust at 256 KiB).
- Cache rule: nothing that changes between requests may enter the system
  prompt. `SessionPrompt` assembles once per session and replays the same
  bytes. The session keeps the result (`SessionRecord::prompt`, a `prompt`
  record of its own in the log) and a resume replays it, until `/reload` or a
  compaction assembles it again and appends a `PromptEpoch`. Only the last
  block, the environment, stays out of the cached prefix.
- `GetPrompt` and `/prompt` show the report. The engine compares each fresh
  assembly with `<data>/prompt-baseline.json` and says what changed
  (`crates/rb-engine/src/prompt.rs`).
- The prompt text names no tools. It says what tools do, so it stays true
  when a tool is added, renamed, or hidden from an agent.

### Compaction

- `crates/rb-agent/src/context/compact.rs` summarizes the older part of a session. The loop
  runs it before a request once the context passes the threshold, and once
  when the provider rejects a request as too long. `/compact` is a daemon
  command: `RunCommand { name: "compact" }` takes the turn slot and runs the
  compaction like a turn.
- The session keeps its whole history. A compaction appends a display-only
  `Role::System` message with a `Compaction` block: the summary and the id
  of the oldest message kept verbatim. `compact::provider_messages` builds
  every request from the latest boundary, so a reload sends the same thing.
- Reasoning blocks are signed against the prefix they were made under, so
  messages kept behind a summary go out without them. Messages stored after
  the boundary keep theirs. A compaction inside a tool round keeps nothing
  and carries the latest user message into the summary, because the open
  call's reasoning must go back with it. The round's tool results go into
  the summary verbatim too, up to the keep budget.
- The cut never separates a tool call from its result, and never passes
  user messages the model has not answered yet. Large tool outputs are
  pruned in the summarizer's input, and cleared in ordinary requests only by
  the first stage below.
- Two stages for an automatic compaction (not `/compact`, not overflow
  recovery). Stage one clears old tool outputs: `compact::plan_clear` leaves
  the newest 40k tokens of output, results the model has not read yet, loaded
  skills (`use_skill`), instruction files (`AGENTS.md`, `CLAUDE.md`,
  `SKILL.md` read with `read_file`) and results under 200 tokens alone, and
  acts only when it frees 20k tokens and brings the context under the
  threshold (both limits shrink with a small window). Otherwise stage two
  summarizes and nothing is cleared. A clear appends a display-only
  `Role::System` message with a `ContentBlock::OutputsCleared` marker naming
  the calls. The log only appends, so stored results are never rewritten.
  `compact::provider_messages` sends each named result with `cleared_at` set
  and every driver puts `model_text::CLEARED_OUTPUT` in its place. A clear
  breaks the provider's cache from the first cleared result on, like a
  boundary does, and a reload builds the same bytes.
- `compact.before` hooks may return `preserve = { key = value }` beside
  `instructions`, `summary` or `skip`. The maps merge (the first hook wins a
  repeated key, 64 KiB in all), land in `ContentBlock::Compaction::preserve`
  and come back as `ctx.preserve` in `compact.after`. A skip drops them. A
  clear fires `compact.before` and no `compact.after`.
- The summary prompt is `core.compact`, the `prompt` component's
  (`runtime/prompt/prompts/compact.md`). A `COMPACT.md` in `.rustbucket/` or the
  config dir replaces it, read through `ctx.read_file`, found the way
  `SYSTEM.md` is. `/compact` is the component's command (`ctx.compact`).
  When it fails or the actor does not answer in 5 s, the built-in compaction
  runs (`command_run::compact_or_fallback`).
- Settings live in `rb.opt.compaction`: `enabled`, `threshold`,
  `keep_recent_tokens`, `model`.

### Sessions on disk

- A session is a directory, `<data>/sessions/<workspace key>/<id>/`. The
  workspace key is the canonical working directory with `/` as `_`. The
  directory holds the log (`log.jsonl`), the lock file, the input queue
  (`queue.json`), the tool output the transcript cut (`tool_outputs/`,
  background job logs in `tool_outputs/jobs/`), the plan (`plan/plan.md`) and
  `blobs/`, the content-addressed store of its images.
  `crates/rb-agent/src/session/LAYOUT.md` lists every name. An item that adds a
  file adds its line there and its constant in `layout.rs`.
- The log is append-only and a storage format: header, `msg`, `meta`, `title`,
  `reset`, `entry`, `entries` and `spend` records. Its header carries `SESSION_FORMAT_VERSION`
  (`rb_schema`), which only a change to the format bumps. A log of a later
  version is refused.
- One process writes a session. `SessionStore::load` and the first `save` take
  the session's lock. It is a POSIX record lock (`fcntl` `F_SETLK`, on `lock`)
  owned by the process, so a forked child between `fork` and `exec` never
  holds it. An in-process registry keeps two tasks of one daemon apart. A second process gets
  `SessionLocked`. The engine releases it when the session closes. Readers
  (`peek`, `list`, `sessions export`) take no lock, so a client that only reads
  a session a daemon writes uses `peek`, never `load`.
- Every save the engine and its turns make goes through `&dyn SessionLog`
  (`Engine::session_log`, `EngineBuilder::session_log`). Reads, renames and
  deletes go to the `SessionStore`.
- What plugins keep in a session is `SessionRecord::entries`
  (`PluginEntry { plugin, kind, at_message, data }`, `rb_schema::session`),
  never sent to a model. Like the title, the store owns the persisted list: a
  plugin writes while a turn holds the record, so `save` does not write the
  field and `load` fills it in as a mirror. The live list is in the store
  (`SessionStore::with_entries`, `append_entry`, `entries`, `root_session`,
  `crates/rb-agent/src/session/entries.rs`), anchored at the transcript's
  length as of the last save, and reaches the log as `entry` records (one per
  entry added at the end) and one `entries` record when a value or a cut
  changed older ones (`flush_entries`, which `release` and `flush` also call).
  The meta record leaves them out. A rewind cuts them with the transcript
  (`truncate_entries` before the save, in the same append, restored if the
  save fails), a fork copies the ones its messages have, and a record from
  before the field has none. Record caps: 256 KiB of data, 10000 per session.
  The two record kinds did not bump `SESSION_FORMAT_VERSION`: they hold plugin
  data only, a build from before them skips them and goes on appending to
  the same log, and the entries stay in the file.
- A session's name is `SessionTitle { text, source }`. `RenameSession` and
  `/rename` set a `user` title. A title with source `auto` never replaces a
  user's (`SessionStore::set_title`).
- `ListSessions` filters by `directory`, `text` (every word in the title or
  first prompt) and the `updated_from` / `updated_to` range, from the index.
  `ExportSession` writes `markdown` or `jsonl`. `rustbucket sessions ls|rm|export` work
  on the files and need no daemon.
- Sessions left in the layout before the directories (flat `<id>.jsonl`, the
  single-file `<id>.json`, `tool_outputs/<id>/`, `plans/<id>/`) move once, on
  the first use of a store built by `Paths::session_store`. Nothing reads the
  old layout after that, so every process builds its store there. A flat log found beside a directory log (a daemon of
  the old version still writing) keeps the one with more messages, and the
  other is set aside as `superseded.jsonl`.

### Steering: input while a turn runs

- A user's message goes to the daemon as `SubmitInput { delivery: Steer |
  Queue | Interrupt, client_msg_id }`, never as a string the TUI keeps. The
  daemon decides what the delivery means: any delivery starts a turn in an
  idle session, so a client never guesses whether one runs. `SendMessage`
  stays for the callers that want a refusal while a turn runs.
- The engine's `turns/queue.rs` is the session's queue, saved to `queue.json`
  at every change. A message has its transcript id from admission and leaves
  the queue only after the saved transcript holds it. A message already in the
  transcript when the session loads is dropped from the queue. Admission is
  idempotent by `client_msg_id` over the last 512 ids.
- A steer joins the turn at its delivery point (`DeliveryPoint::deliver_steers`
  in `rb-agent`): once per provider request, as a plain user message right
  after the pending tail and in front of that request's notes. It is never a
  note, and only the engine's queue produces one. A turn that is about to end
  with a steer waiting goes on with it. A turn that cannot take one (a
  compaction) leaves it as a queued message.
- `Queue` and the messages a turn leaves behind start the next turn, one per
  turn, oldest first, when the slot frees (`Engine::schedule`, after
  `TurnReady`). `Interrupt` cancels the running turn through its token and goes
  ahead of the rest. The turn slot and the queue change together under the
  slot lock, so a message is never left with no turn to start it.
- A `TurnSlot` (`turns/slot.rs`) is the only way to hold a session's turn
  slot: a turn, a command, a rewind, a reload, a child run or a close. It
  holds the slot's cancel token and the admission a swap's drain waits for,
  and letting go of it, by a call or a drop, frees both and schedules the
  session.
- Each session has a news epoch (`turns/inbox.rs`). The stores move it
  when they take news: the input queue when a message becomes takeable, the
  note queue for a note that asks for a wake or an actionable delegation
  message (never a passive one), the run table when a child ends. A
  producer only pushes: the store's `on_push` moves the epoch and schedules
  the session. `wait` watches the epoch and reads the stores again each time
  it moves. It ends for a watched child's end, a message, a steer, a queued
  message or a wake note; with `until = all`, only the end of a job or a
  monitor the session started counts among the notes. The roster keeps the
  rows of the runs a wait watches.
- `Engine::schedule` (`turns/schedule.rs`) is the one place that decides
  what starts next in a session: nothing while it closes, for a child (its
  run takes its own queue), while its slot is held or while a swap drains;
  else the next waiting message, else a wake turn within the hourly cap.
  An approval that waits holds back wakes and every message but one that
  supersedes it. Opening a session schedules it, unless messages wait in
  its queue: a client starts those (`RunQueue`).
- Input requests of one session run in their own ordered lane in the daemon, so
  a steer is neither reordered nor held behind an attach that waits for a turn.
- A comment on an approval (`ApprovalDecision::reason` on an approved call
  without a `choice`) is admitted as a steer.
- A child agent takes input as any session does. Its run holds the child's
  turn slot from start to end, with a token per turn under the run's, and
  its steers come from the child's own queue beside the `ChildSteer`
  mailbox (`ChildSteers`). When a turn ends the run starts the next one
  with a waiting message (`next_child_turn`); with none the slot frees
  under the same lock and the run ends. No plain turn ever starts for a
  child. A message to a finished child runs it again under its parent's
  authority (`submit_to_finished_child`). The input owner of the root owns
  the input of every agent below it (`require_input_authority`).

### Images

- An image is `ContentBlock::Image(ImageRef)`: a hash into the session's
  `blobs/`, the media type, the byte and pixel size, a name (`Image #1` for a
  paste, the path for a file) and, when ingest changed the bytes, the
  original. A tool result carries its pictures in `images`, so a cleared
  result drops them with its text. The transcript never holds bytes.
- Sources: a client's `images` on `SendMessage`, `SubmitInput` and
  `EditQueued` (a paste, an `@path.png` mention, `rustbucket run --image`),
  `read_file` on a PNG, JPEG, GIF or WebP (found by its first bytes, not its
  name), and an MCP tool's image result. A picture is an `ImageInput`: an
  `Upload` of bytes, or `Stored`, a reference to a picture the session holds
  already. Tools hand the host `ToolOutput::images` as bytes. `ToolExecutor`
  ingests them, and the engine (`Engine::image_blocks`) ingests a client's
  uploads. Both go through `rb_agent::images::ImageIngest`: convert, then
  store. Conversion decodes the picture completely (a good header over a cut
  body is refused, also when it fits), downscales it to the provider's
  longest side and byte target (`ModelCatalog::image_limits`: 1568 px for
  Anthropic, 2000 for OpenAI, about 500 KB) and keeps the original next to
  the copy. A picture that already fits is stored as it came. No provider's
  edge may pass 2000 px: images stay in the history across a provider switch,
  and Anthropic refuses a request of more than 20 images with one past that.
  One that cannot be attached is named in the result's text, and its bytes
  are saved beside the session's spilled output, where `read_file` opens
  them.
- Decoding runs in a helper process, never in the daemon (the rule under Tool
  Code). The host names the command (`rustbucket convert-image <max edge> <max
  bytes>`, `EngineBuilder::image_helper`), `ProcessConverter` starts it
  through the engine's `Exec` (`ExecPurpose::Helper`), writes the picture to
  its stdin and reads one header line and the bytes from its stdout. The
  helper limits its own address space and CPU (`rb_tools::process_limits`,
  shared with the page converter), and the daemon bounds its wall time (40 s)
  and output. Without a helper every image is refused. `InlineConverter`
  runs the library in the calling process: tests use it, the daemon never
  does.
- A message the user sent and takes back (a rewind, a fork, a queued message
  pulled back) returns to the input box with its chips, and its pictures
  return as `ImageInput::Stored` references from `TurnInfo::images` and
  `QueuedInput::images`: the bytes never travel to the client. The daemon
  rebuilds the reference from the stored bytes (`ImageIngest::adopt`) and
  refuses one the session does not hold. A fork brings the blobs of the turn
  it was cut before, for that. The client renumbers the chips of a returning
  message that collide with pictures already waiting in the box.
- A served MCP call (`rustbucket mcp serve`) answers with the pictures its tool
  returned, as MCP image content, stored the same way.
- Before each request `images::prepare_messages` makes the history fit the
  model: a model without vision (`ModelCatalog::supports_vision`, true when
  the registry does not know the model) gets a one-line placeholder for each
  image, and past the provider's image count or byte budget the oldest
  images become placeholders in one batch, a pure function of the history so
  the prompt cache rebuilds once per batch. `load_bytes` then reads what is
  left into `ProviderRequest::images`, and each driver writes it in its own
  form: an Anthropic `image` block (in the `tool_result` content for a
  result's), an `image_url` part (a result's images follow the tool messages
  in one `user` message), an `input_image` part.
- Compaction lists the images of the summarized part by name in the
  summarizer's input and never sends them. A fork brings the blobs its
  messages name.
- The TUI reads the clipboard (`clipboard::ClipboardImages`: `wl-paste`,
  `xclip`, `pngpaste`), puts an `[Image #N]` chip in the input and keeps the
  bytes in `SurfaceState::attachments`. The pictures whose chip is still in
  the text go with the message, and the daemon does everything else.

### OS-specific code

Rustbucket runs on Linux. macOS is being ported to, and `rb-sys` is where
the two differ.

- A call that Linux and macOS spell differently goes in `rb-sys` as one
  function named for the question (`process::state`, `fs::exchange`), with
  the answer in `linux.rs` and in `macos.rs`. The caller names no system: no
  `cfg(target_os)`, no `/proc` path, no Linux-only `libc::SYS_*` number.
- A function that may be unable to tell returns `io::Result`. The caller
  writes down what an unknown means for it (`process::is_live` counts it as
  alive, the temp-file sweeps keep the file). A helper that folds "could not
  tell" into a `bool` hides a security or data-loss decision.
- Where one system gives a weaker guarantee, the function's doc says so
  (`Process::signal`, `die_with_parent`).
- `macos.rs` is type-checked in CI (`rb-sys-macos`) and has run on no Mac.
  Check a change to it with `cargo clippy -p rb-sys --all-targets --target
  aarch64-apple-darwin` after `rustup target add aarch64-apple-darwin`.
- Still Linux-only, each behind its own `cfg` or a `/proc` path, and not yet
  questions with two answers: the running image as a program to start
  (`/proc/self/exe`, `/proc/<pid>/exe`, `/proc/self/fd/<n>` in `run.rs`,
  `handoff_cmd.rs`, `control.rs`, `resume_view.rs`, `rb-client`'s
  `peer_image`, `rb-diagrams`), the exec supervisor
  (`rb-tools/src/exec_supervisor.rs`), `rb-harness`'s namespaces, and the
  liveness check of `rb-sweep`, which stays std-only and is mirrored in
  shell.

### General

- Prefer simplicity over abstraction.
- Fix problems at the source, not at symptoms.
- Remove obsolete code aggressively.
- Keep the daemon minimal and the protocol typed.

## Key Commands

```sh
just build -p rustbucket   # build what you run
just run                   # daemon + TUI against a per-worktree data dir
just daemon                # daemon only
just test -p <crate>       # one crate's tests
just clippy                # all targets, warnings denied
just script-tests          # deterministic script tests, no credentials needed
just gate                  # test-lint, script tests, fmt, clippy and tests under the leak check
just leak-check            # every test, fail if the run leaves anything behind
just hooks                 # use .githooks: fmt on commit, fmt and clippy on push
```

The git hooks never run tests. CI runs them, and GitLab merges a merge request
only when its pipeline passes. Before you commit, run the tests of the crates
you changed (`just test -p <crate>`).

Build recipes run cargo through `scripts/cargo`, which queues for one of a
few machine-wide build slots (`RB_BUILD_SLOTS`, default 4) so parallel
worktrees cannot exhaust RAM. Plain `cargo` shares the same target dir and
cache and only skips the queue. Build output lives in `<worktree>/target`.
Never set `CARGO_TARGET_DIR`.

`docs/coding-evals.md` describes the opt-in coding-task suite. Live-model
runs are not part of the deterministic gate.

## Test Temp Directories

A test never leaves a directory, a file or a process behind. Leaked temp
directories can exhaust a machine's inodes and stop every command on it.

- Make a directory with `rb_testing::TestDir::new()` and keep the guard for
  the length of the test. It removes itself on drop. It derefs to its path,
  and `dir.socket("d.sock")` is a path for a Unix socket that fails with a
  clear message when the base makes it longer than 107 bytes. Never build a
  path from `std::env::temp_dir()` and a unique name.
- The base is `RB_TEST_TMPDIR`, else `TMPDIR`, else `/tmp`. Keep it short
  (socket paths count the parent). `RB_KEEP_TEST_DIRS=1` keeps every
  directory and prints its path.
- Every test process runs with `TMPDIR` at a fresh run parent,
  `/var/tmp/rbt/rb-r<pid>`: `scripts/cargo` (which every build and test
  recipe goes through) makes it, points `TMPDIR` at it and removes it when
  the run ends. The plain `tempfile::tempdir()` and `TempDir::new()` calls
  test code makes land under it, so one removal takes a whole run and a
  killed run leaves one directory instead of hundreds of `.tmp*` entries.
  A killed run's parent is swept like any other stale name (below).
  `RB_KEEP_TMPDIR=1` in the environment keeps the old behavior (whatever
  `TMPDIR` already pointed at), and running plain `cargo test` without
  `scripts/cargo` never gets a run parent.
- Every test directory of one process sits under a per-process parent in the
  base, `rb-t<pid>`. `TestDir`, the scratch roots of `rb_script::testing` and
  `rustbucket plugin test`'s scratch all nest there. Each parent carries an
  owner marker that the sweep reads. The base stays what `TMPDIR` says (a run
  parent included), so a run's layout nests as
  `/var/tmp/rbt/rb-r<build>/rb-t<test>/...`, still short enough for the
  longest socket path the suite binds.
- The first directory a process makes sweeps stale parents: the `rb-t<pid>`
  ones in the base and, when the base is itself a run parent, the `rb-r<pid>`
  ones beside it. The sweep lives in `rb-sweep`, shared by every Rust caller.
  `scripts/cargo` mirrors it in shell for the run parents it makes. A parent
  is removed only when its marker names a process that is gone or whose pid
  was reused (the pid and the start time from `/proc/<pid>/stat`, field 22)
  and the parent's mtime is older than a six-hour grace period. A parent with
  no marker gets only the grace period. Only names of exactly `rb-t<pid>` or
  `rb-r<pid>` in canonical decimal (digits, no leading zeros, nonzero) are
  touched. The sweep stands down under `RB_KEEP_TEST_DIRS=1`, and off Linux,
  with no `/proc` to ask, it removes nothing.
- A parent goes away when the last directory in it does, so a finished run
  leaves the base as it found it. Every change to a process's own parent and
  every check of its marker (`rb_sweep::owner_marker_present`) hold one lock
  in `rb-sweep`, so no thread of the process sees the parent without its
  marker. Another process takes no lock because the grace period spans that
  window many times over.
- `rb-tui` links no `rb-testing` (the layers forbid the edge) and uses
  `tempfile::TempDir` directly. The engine's test helpers (`fake_config`,
  `test_session`, `FnProvider`) are one file, `crates/rb-engine-testing/src/lib.rs`.
  `rustbucket` and `rb-daemon` list that crate in `[dev-dependencies]`. The engine's
  own unit tests include the same file as `crate::testing` with `#[path]`,
  because a dev-dependency on a crate that depends on the engine builds the
  engine twice. Keep the file to the engine's public API plus the hidden
  `*_for_test` methods in `rb-engine/src/for_tests.rs`. It cannot use a
  dev-dependency itself: `fake_config` and `test_session` make their
  directories under one root per process, removed when the process exits.
  `scratch_dir()` gives a test a directory of its own under it. An engine or
  a session store lives on one of those, never on a `TempDir` that drops with
  the test: the engine's tasks (a child's teardown, a wake turn) outlive the
  test body until the runtime is dropped, and a save after the removal
  recreates `.tmpXXXX/sessions/_tmp/<id>/lock` and fails the leak check.
- `rb_script::testing`, `rb_script::script::test_bindings` and the
  `LuaHost` test hooks are always compiled and hidden from the docs. A cargo
  feature that only tests enable builds the crate twice, once for `cargo
  build` and once for `cargo test`. The test bindings stay behind a runtime
  switch (`test_bindings::enable`) that no production code calls.
- A test that wants an ordinary working directory and writes nothing may use
  `env!("CARGO_MANIFEST_DIR")`.
- The end-to-end `Env` removes its roots on drop, after the daemon it started
  has exited, and kills a daemon that will not exit.
- A test that counts instruction files sets a boundary of its own: the walk
  goes up to the filesystem root, so it cannot assume the ancestors of its
  temp dir are empty.

## Test Conventions

A test is deterministic, hermetic and idempotent. It holds as root and as a
normal user, on a busy machine and in any order. `clippy.toml` and
`scripts/test-lint.sh` ban the usual ways to break that.

What to test:

- Test at the cheapest level that observes the behavior. A unit test beats
  an engine test beats an e2e test. An e2e test covers wiring only and is
  never a twin of an engine or script test.
- Cases that differ only by a literal are one table-driven test, one row each.
- Do not test a fixture or a test helper.

Banned in new tests, with what to use instead. A test waits on a signal and
never on the clock:

- `std::thread::sleep` and `tokio::time::sleep`. Wait on a signal: a channel,
  a `Notify`, a `watch`, a child's exit. In async code that only needs the
  runtime clock, `#[tokio::test(start_paused = true)]` moves time by hand.
- `std::time::Instant::now` and `SystemTime::now`. Take the time as a
  parameter. Never assert on `elapsed() <`: a wall-clock budget fails on a
  loaded machine. The one exception is a backstop, `elapsed() < HANG_LIMIT`
  written as that comparison, which turns a hang into a failure.
- `std::env::set_var`, `remove_var`, `set_current_dir`. They change the whole
  process, so tests race. Pass the environment in and resolve paths against
  an explicit base.
- `tracing::subscriber::set_global_default`. Use a scoped subscriber.
- `pgrep` or any scan of the host's process table. Ask the supervisor for the
  pid, or wait on the handle you own.
- `from_mode(0o0..)` or `from_mode(0o4..)` to fake a fault. Root reads past
  those modes. Inject the failing operation.
- `#[ignore]` in `src/` or `tests/`. An ignored test is a dead test. A
  profiling harness that has to stay is counted in the baseline and runs only
  on request (`cargo test -- --ignored`).
- `return;` after an environment or tool probe. A test that needs a host tool
  fails loudly when the tool is missing. It never skips and passes.

The ratchet has two halves.

- Clippy bans `thread::sleep`, `env::set_var`, `env::remove_var`,
  `env::set_current_dir` and `tracing::subscriber::set_global_default`
  everywhere (`clippy::disallowed_methods`). A site that still needs one
  carries `#[expect(clippy::disallowed_methods, reason = "...")]` on the
  smallest statement that takes an attribute. A reason that starts with
  `ratchet:` is debt: fixing the site deletes the `expect`, and clippy
  fails on an `expect` that no longer fires. Any other reason says why the call
  is right for good. Never add a `ratchet:` line.
  `grep -rn 'ratchet:' crates | wc -l` is the remaining work.
- `scripts/test-lint.sh` counts, per file, the smells clippy cannot see:
  `pgrep`, `from_mode(0o0`/`0o4`, `elapsed() <`, a `return;` after a probe,
  `Instant::now`, `SystemTime::now`, `thread::sleep` and `tokio::time::sleep`
  in test code, and `#[ignore]`. The counts live in `scripts/test-lint.baseline`
  (`path rule count`). A count above its baseline fails and lists the hits. A
  count below it prints a notice and passes. `--list` prints every hit. It runs
  in `just gate` and in the CI `test-lint` job. Its own cases are in
  `scripts/test-test-lint.sh`, which the same job runs.
- The `return;` rule sees names, not meaning. It flags a bare `return;` in
  two cases. First, it is the first statement of an `if` or `let .. else`
  block (a multi-line condition counts) whose condition contains
  `env::var(` or `env::var_os(`, `which(`, or a call to any fn whose name
  contains `supported`, `available` or `installed`. Second, it sits within
  four lines after a line with `skipped:`, `skipping:`, `eprintln!(` and
  `skip`, `git_available(`, `which(`, `_available()`,
  `var_os(..).is_none()` or `env::var(..).is_err()`. It does not see a probe
  behind a helper with another name, a skip by `match`, `?` or
  `return Ok(())`, or a `return;` after other statements in the block. Review
  a test that probes the host by eye.
- What to do when the check fails or the baseline is stale:
  - A site that is right for good: put `// test-lint: allow(<rule>): <reason>`
    on the line or on the comment line above it. The scan skips it and the
    baseline never counts it. It is the permanent `expect` of this half. The
    reason is required. A marker with no reason, an unknown rule or no hit to
    skip fails the check, and `--update` does not accept it. A
    `probe-return` marker can also sit above the `if` that opens the block.
  - A fall (you fixed a site): run `scripts/test-lint.sh --update` and
    commit the baseline. A fix MR can skip this and lower the baseline later.
  - A moved or split file: run `scripts/test-lint.sh --update`. It accepts a
    per-file rise when no rule's total over all files rose against the tree at
    the merge base with `origin/main`. Only a fall made on your branch can
    fund a rise. The baseline is not the reference, because it can carry
    headroom from an MR that fixed sites and skipped `--update`. A per-file
    rise needs the updated baseline to match every file for that rule, with
    no net increase. The script cannot tell a move from one site fixed
    in one file and a new one added in another, so read the baseline diff.
    Without an `origin/main` ref the script uses the baseline and the headroom
    is open. CI clones in full and fetches `origin/main` for this.
  - A net rise (a real new smell): `--update` refuses. Fix the site, or mark
    it with the marker and a reason.
  - A baseline conflict: keep either side and run `scripts/test-lint.sh
    --update`.

## Build Hygiene

Cargo never collects `target/`. Every toolchain bump, profile change and
dependency update leaves the previous set of artifacts behind, and rustc
keeps one incremental cache per build configuration. The settings keep one
generation small. The recipes remove the old ones.

Settings in the root `Cargo.toml`, which is a virtual manifest, and in
`crates/rustbucket/Cargo.toml`. Profiles apply at the workspace root only, so every
`[profile.*]` table stays in the root file:

- `[profile.dev]` sets `debug = "line-tables-only"`, so backtraces show
  file and line for rustbucket's own code.
  `[profile.dev.package."*"]` sets `debug = false` for dependencies.
- There is no `[profile.test]`. Test builds inherit `dev`.
- A few crates build optimized in dev and test builds: the Lua VM
  (`mlua-sys`, `lua-src`) and the highlighter and Markdown crates (`syntect`,
  `fancy-regex`, `regex-automata`, `regex-syntax`, `flate2`, `miniz_oxide`,
  `bincode`, `pulldown-cmark`). Unoptimized they slow the Markdown transcript
  tests several times over.
- One binary, `rustbucket`, with `test = false`. `just install` copies it to
  `~/.local/bin` and links `rbk` to it. The library has
  `doctest = false`. Both tables are in `crates/rustbucket/Cargo.toml`.
- `[profile.release]` sets `strip = "symbols"` and keeps unwinding
  panics. Thin LTO measured slower and no smaller, so it is off. A
  stripped binary prints raw addresses in backtraces. Build with
  `CARGO_PROFILE_RELEASE_STRIP=none` to debug a release crash.
- One set of artifacts serves `cargo build` and `cargo test`. A feature that
  a dev-dependency turns on, and that a normal build does not, builds the
  crate and everything above it twice into one target directory. Keep these in step: no `test-support`
  features (see Test Temp Directories), and the workspace `tokio` enables
  `test-util` and `rmcp` enables `elicitation` for every build, because
  dev-dependencies of `rb-agent`, `rb-tools` and `rb-mcp` need them. Check
  with `just build` straight after `just test --no-run`: it must compile
  nothing. A dev-dependency that adds a new feature to a shared dependency
  breaks this. Add the feature to the workspace table instead.
- Integration tests under `tests/` each link the crate's whole dependency
  tree into a binary of its own. Keep one `tests/it/main.rs` per crate (or
  put the tests in the lib test binary), and add a separate binary only for
  a test that needs its own process: `rb-engine/tests/frame_memory.rs`
  installs a counting global allocator, and `rustbucket/tests/e2e` runs the built
  `rustbucket` binary (`CARGO_BIN_EXE_rustbucket`).
- `split-debuginfo = "unpacked"` is off. It saved little, left thousands of
  `.dwo` files in `deps/`, and a copy of the binary (`just install`) loses
  file and line in backtraces once `target/` is swept.
- Dev builds keep incremental compilation. CI sets `CARGO_INCREMENTAL=0`.
- `.cargo/config.toml` caps parallel jobs at 6 and links through
  `scripts/linker`, which uses mold when it is installed and rustc's default
  otherwise. The linker is config, not a flag, so every cargo invocation
  shares one fingerprint.

Recipes:

- `just gate`: `scripts/test-lint.sh`, the script tests,
  `cargo fmt --all -- --check`, clippy on all targets with warnings denied,
  and every test under `scripts/leak-check.sh`.
  Run it before you finish a change.
- `just leak-check [cargo test args]`: runs the tests against a private base
  directory (`RB_TEST_TMPDIR`, a fresh `lc.*` under the outer base) and fails
  when an entry or a process of the run remains. It prints the entry count of
  the outer base before and after. Set `RB_TEST_TMPDIR=/var/tmp/rbt` to put
  the private base on disk.
- `just target-size`: size of `target/` by profile and kind of output.
- `just sweep [days]`: remove incremental caches and artifacts unused for
  `days` days (default 14). `just sweep-dry [days]` lists what would go.
  `scripts/sweep-target.sh` does the work and uses `cargo-sweep` for the
  unit sweep when it is installed.
- `just clean`: remove everything.

Run `just sweep` after a toolchain bump or a profile change. Set
`RB_CARGO` to replace `scripts/cargo` in the build recipes
(`RB_CARGO=cargo` skips the slot queue).

## Fast Rebuilds

The self-dev loop is edit, `just build -p rustbucket`, then reload with the
`selfdev_reload` tool, which a session with self-dev rights has
(`rustbucket --self-dev`, `/selfdev on`; `docs/selfdev-handoff.md`). The
call waits until the new daemon runs and returns its outcome. Never run
`rustbucket server restart` or `rustbucket update` from a shell tool.

Rough cost, warm and linked with mold: a function body edit in `rustbucket`
or `rb-tui` takes a few seconds. An edit in `rb-engine`, `rb-script` or
`rb-agent` takes a few seconds more, and `rb-schema` more still. A field of a
struct that `Engine` holds costs the most, because it re-checks most of
`rb-engine`. A cold build of every crate and dependency takes about a minute.

Most of an `rb-engine` rebuild is rustc's single-threaded front end.
`scripts/rustc-parallel-frontend` runs it on more threads when set as
`RUSTC_WRAPPER` with `RB_FRONTEND_THREADS=8`. It cut struct-edit rebuilds by
a third, but on rustc 1.93 it corrupted the incremental cache twice (an
internal compiler error while loading the dep graph), so it is not wired in.
Use it only for a target dir you can rebuild.

- rustc's incremental cache is keyed on compiler flags. Keep one setting of
  `RB_FRONTEND_THREADS`, `RUSTFLAGS` and `RUSTC_WRAPPER` for the life of a
  target dir. A changed flag rebuilds every crate from scratch.
- Each worktree builds into its own `target/`. Two worktrees never share
  one: cargo names a path crate by its path inside the workspace, so the
  second worktree overwrites the first one's artifacts.
- Build what you run: `cargo build -p rustbucket`, not the workspace. While
  iterating, use `cargo check -p <crate>` and `cargo test -p <crate> --lib
  <filter>`. Every test target is a separate harness, and the engine's lib
  tests rebuild most of the engine.
- Types `Engine` reaches are expensive to change: a new field re-checks most
  of `rb-engine`. Batch such edits, then build once.
- Engine-owned state never holds the engine directly (see Daemon Code).
