# rustbucket

A coding agent for your terminal. A daemon runs the model, the tools and the
sessions. A terminal UI sits on top. Lua scripts change almost everything
else.

You ask for a change, a fix or an explanation. The model reads files, edits
code and runs commands. Edits and shell commands ask first, until you tell
it otherwise.

## Install

You need a Unix system, [`just`](https://github.com/casey/just) and Rust.
`rustup` picks the toolchain from `rust-toolchain.toml`.

```sh
git clone <repository-url> rustbucket
cd rustbucket
just install
```

`just install` builds a release binary and copies it to `~/.local/bin/rustbucket`.
It also links `~/.local/bin/rbk` to `rustbucket`. They are one program. Set
`RUSTBUCKET_INSTALL_DIR` to install somewhere else, and put that directory on
your `PATH`. The docs call the command `rustbucket`.

## First run

```sh
cd your-project
rustbucket
```

The TUI starts a daemon when none runs. Configure a provider before sending
your first request:

- Type `/providers`, pick one and press `enter`. Paste a key when asked.
- Or put this in `~/.config/rustbucket/init.lua` and set `ZAI_API_KEY`:

```lua
rb.providers.register("zai-coding")
```

Providers in the catalog: `anthropic`, `openai-chatgpt`, `zai`,
`zai-coding`. You can declare any OpenAI-compatible endpoint too.

Then type a request. `/help` lists the commands. `/exit` quits the TUI and
ends its session. The daemon keeps running.

## How it runs

- `rustbucket server` is the daemon. It owns sessions, tools, providers, hooks
  and permissions.
- `rustbucket` is a TUI client. It only draws and sends keys.
- They talk over a Unix socket in the data directory. The protocol is
  newline-delimited JSON.
- The first client starts the daemon. It keeps running after the last
  client leaves.
- A session lives while a client holds it. When its last client leaves, by
  `/exit`, Ctrl-C or a closed terminal, the session ends: its turn, agents,
  monitors, jobs and MCP servers stop, and it is saved. `--resume` opens it
  again. An open checklist returns with its saved statuses. The agent gets
  a timestamped note about agents, jobs and monitors active at close. They
  stay stopped until you ask for them.
- Use `/rename my important session` to name a session. Resume by ID or
  exact title with `rustbucket --resume "my important session"`. IDs take
  priority and UUIDs are reserved for IDs. If names collide, choose one of the listed
  IDs. The same lookup works with `rustbucket run --resume`.
- `/reload` rereads daemon and session config. Other affected sessions
  pick it up when idle. Use it first for changes to project config or the
  set of plugins the daemon supplies.
- `/restart` restarts just this terminal client and reconnects to the
  same live session using the running daemon’s executable. Finish active
  work first. In dangerous mode, choose `[Y]` to keep it, `[N]` to switch to
  regular, or `[Esc]` to cancel. With `/mouse on`, click a choice. Send or
  remove draft images first.
- Several clients can use one daemon. `rustbucket attach ID` opens a second
  view of a live session. `rustbucket ps` lists the live sessions with their
  agents and clients, and `rustbucket detach` detaches a client.
- `rustbucket run "prompt"` is a client with no UI, for scripts and CI.
- `rustbucket server restart` waits for active work, checkpoints sessions
  and checks that interactive clients reconnect. Its table shows remaining
  work, newly added and cleared entries, elapsed time and the refresh
  interval. Redirected output only reports changes. Idle terminals can stay
  open. Background children pause after the current tool batch and resume
  with their saved history after the switch, rollback or cancellation.
  Foreground calls and team members finish normally. Running servers keep
  their process and block the switch until they exit or you stop them with
  `/jobs`. Ctrl-C cancels a pending drain. If builds are incompatible, finish
  the work, close the clients and resume with the matching build. A cold
  restart with `--force` can interrupt all sessions.
- `rustbucket server status`, `rustbucket server reload` and `rustbucket server kill`
  manage the daemon. Saved sessions do not prevent a kill. An active turn
  or another connected client (even an idle TUI) does. Close the client
  first or use a graceful restart to let it reconnect.
- A marked `init.lua` configures daemon, session and UI hosts through shared
  declarations and host-specific callbacks. Split it into explicitly required modules.
- The defaults are Lua files that ship in the binary. You replace the ones
  you dislike.

## Storage locations

Rustbucket reads directory settings when the process starts. Rustbucket
overrides name final directories. Each absolute XDG home gets a `rustbucket`
subdirectory. Empty variables and relative XDG paths are ignored.

| Files | First choice | XDG home | Default without overrides |
| --- | --- | --- | --- |
| Config, user plugins and skills | `RUSTBUCKET_CONFIG_DIR` | `XDG_CONFIG_HOME` | `HOME/.config/rustbucket` |
| Sessions, state, credentials, logs, daemon socket and PID | `RUSTBUCKET_DATA_DIR` | `XDG_STATE_HOME` | `HOME/.local/state/rustbucket` |
| Exports | `RUSTBUCKET_DATA_DIR`/exports | `XDG_DATA_HOME` under `rustbucket/exports` | `exports` inside the state directory |
| Model caches | `RUSTBUCKET_CACHE_DIR` | `XDG_CACHE_HOME` | `HOME/.cache/rustbucket` |

`RUSTBUCKET_SESSIONS_DIR` independently overrides the entire sessions
directory. To move off a network home, stop the old daemon before changing
the environment. Copy any existing files you want to retain, preserving
permissions, then start all clients with the same settings. Changing the
roots does not copy old data or change the environment of a running daemon.

## Tour

- [Session goals](runtime/doc/goal.md) keep working across turns by default.
  Try `/goal Fix the failing parser tests` or choose reminders only with
  `rb.opt.goal.mode = "periodic"`.
- [Scheduled prompts](runtime/doc/loop.md) run between turns. Try
  `/loop 5m Check CI and stop when it finishes`.
- [Peer messaging](runtime/doc/agents.md#messaging-between-independent-sessions)
  lets agents in separate terminals coordinate after both owners approve.
  Use `/peers` to see or revoke permissions.
- `/settings` and `/plugins` open the General and Plugins tabs of the same window.
  Enable [suggestions](plugins/suggestions/doc/suggestions.md) there for
  optional Tab completion of a follow-up message. It costs an extra model request.
- Enable [notify](plugins/notify/doc/notify.md) in `/plugins` and set
  `terminal` to `bell` to ring when a turn ends or the agent needs an answer.
- Tools: read, search, edit and write files, run shell commands, fetch
  web pages, run background jobs and watch them.
- Permissions use Lua rules, standing approvals and workspace roots.
  The default mode is `auto`. Choose a reviewer under `/settings` → Auto review
  → Model. Until you choose one, sessions open in `regular` and explain why.
  In `plan` mode you approve a plan before work starts. The `dangerous` mode
  requires an explicit launch option.
- Sessions: every session is a file. Resume it, rewind to an earlier
  prompt, fork it, export it as Markdown. Long sessions compact
  automatically.
- Providers: Anthropic, ChatGPT plans, z.ai and OpenAI-compatible
  endpoints. Switch the model per session and set reasoning effort.
- Subagents: the model starts child agents such as `explore`, `planner` and
  `reviewer`, in the foreground or the background.
- Hooks: Lua functions or shell commands run on tool calls, session events
  and compaction. They can allow, deny or change what happens.
- MCP: connect stdio and HTTP servers. Their tools go through the same
  permissions.
- Skills: a `SKILL.md` file becomes a `/name` command and a tool the model
  can load. The built-in `rustbucket:configure` edits your config when you
  ask for a change to keys, the status line, themes, providers or
  permissions. `rustbucket doc` prints the docs that ship in the binary.
- Headless: `rustbucket run` prints the answer, JSON or an event stream, and
  returns an exit code.
- The TUI: Markdown with syntax highlighting, a command palette, `@` file
  mentions, transcript search, themes, layouts and dictation. `/help` lists
  the commands.

## Checked CLI answers

Use `rustbucket run --output-format json` for a result envelope or
`--output-format stream-json` for newline-delimited events. Pass a schema
to require a usable JSON answer in any output mode.

```sh
printf '%s\n' '{"type":"array","items":{"type":"string"}}' > findings.json
rustbucket run --output-schema findings.json 'List the failing checks. Return [] if none.'
```

The default text mode prints the checked JSON value alone. With either JSON
mode, consume `structured_output` on a successful `result` event. A valid `[]`
exits zero. A missing or invalid answer exits 1 with `invalid_output` and
no checked value. Earlier provider or permission failures keep their own
status. An invalid schema exits 2 before opening a session.

Schema files can contain up to 8 KiB. Use an object or array root and the
[tool schema subset](crates/rb-tools/src/schema_check.rs). The CLI appends
the schema to each user message it sends. Keep sensitive data out of it.
It checks the whole final answer locally, up to 64 KiB. Intermediate stream
events can contain unvalidated text.

## Plugins

Plugins extend the daemon, individual sessions and the UI through Lua,
commands, tools, hooks, skills and MCP declarations. Bundled defaults are
plugins too; user and trusted project plugins can replace them. The bundled
runtime documents its pieces in [runtime/doc](runtime/doc), and
[tests/fixtures/starter](tests/fixtures/starter) is a modular starter config.

## Development

[AGENTS.md](AGENTS.md) holds the engineering rules. The checks that gate a
change:

```sh
just gate
```

It runs the deterministic Python script tests, `cargo fmt --check`, clippy
with warnings denied, and every Rust test under the leak checker. Live-model
coding evaluations are separate and opt-in.

### Record a terminal session

Use `just record-tui` to review motion, cursor behavior and inline graphics.
It builds the local `rb-harness`, runs a scripted model in a real terminal
on a private Xvfb display, and writes 60 fps MP4s to `target/recordings/`.
It uses a temporary home and a private session bus. It needs no provider
credentials and leaves your desktop out of the recording.

```sh
just record-tui                                 # typing in Ghostty and Kitty
just record-tui kitty --scene scroll            # scroll past a Mermaid diagram
just record-tui ghostty --theme github-light --out-dir target/light
just record-tui both --script demo.json
```

On Linux, install the selected terminal(s), Python 3, Xvfb with `xvfb-run`,
`xauth`, `dbus-run-session`, `xdotool`, and FFmpeg with x11grab and libx264.
The harness needs unprivileged user namespaces. The automated script tests
run without graphics dependencies. The recordings are for visual review.
Use `scripts/tui-terminal-bench.py` for latency measurements.

A custom script is a JSON array. Each step starts with a delay in milliseconds
from the start of the previous step, followed by the harness verb and its
arguments as separate strings. Save this example as `demo.json`.

```json
[
  [0, "prompt", "What changed?"],
  [200, "say", "--partial", "The first packet "],
  [450, "say", "and the second form one reply."],
  [800, "type", "Show me the tests"]
]
```

Use `prompt`, `say`, `think`, `type`, `key`, `mouse`, `theme` or `cmd` from
the harness commands (`rb-harness --help`). A plain `say` finishes a partial reply.
A script with mouse events starts with mouse capture on. Run only trusted
scripts. A successful run replaces the file for that scene and terminal,
such as `demo-kitty.mp4`. Use separate output directories for comparisons.
