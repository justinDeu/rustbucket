# OpenCode-inspired Lua configuration

A Lua configuration for **rustbucket**, targeting the dark OpenCode 1.19.3 terminal
UI through generic extension APIs. Requires the integrated UI-extensibility base.
The running harness and daemon-owned permissions remain rustbucket's.

## Run

Copy `init.lua` and `lua/` together into a separate configuration directory, or:

```sh
export RUSTBUCKET_DATA_DIR="$(mktemp -d /tmp/rb-opencode.XXXXXX)"
RUSTBUCKET_CONFIG_DIR="$PWD/tests/fixtures/opencode" /path/to/this/build/rustbucket
# After closing the client:
/path/to/this/build/rustbucket server kill
```

Use your normal provider setup separately; this fixture supplies no credentials,
providers or model defaults. It adds an opt-in `build` permission mode with safe
ask defaults; it does not select that mode or broaden startup grants. The shipped
mode-change reminder describes its guidance to the model. Do not point an
experimental client at a live daemon's data directory. Stop a daemon you started
with the same `RUSTBUCKET_DATA_DIR` and `rustbucket server kill` when finished.
`init.lua` is the unified entrypoint. `inspect.py` is a test, not part of the config.

## Presentation and keys

- OpenCode dark palette: near-black canvas, charcoal panels, peach accent,
  muted gray text, purple headings, green inline code.
- Centered 75-cell home composer with outer padding, shaded custom left edge,
  growing native multiline editor, real permission mode/model/provider metadata.
- Searchable shaded 60-cell pickers positioned one quarter down the terminal,
  clamped with margins and dim backdrop. Horizontal approvals keep the native
  once/session/project/reject scopes and confirmation requirements.
- `Ctrl-P`: command palette. `Ctrl-X` then `m`: model picker;
  `t`: theme picker; `l`: sessions; `n`: new session; `e`: external editor;
  `g`: native turn/rewind picker (not a silent transcript jump);
  `b`: toggle the wide sidebar or open narrow session details; `a`: Build/Plan modes;
  Down: first live child; Right/Left: next/previous live sibling; Up: parent;
  `s`: usage; `c`: compact. Tab/Shift-Tab cycle Build/Plan only after native
  completion has first refusal. All bindings are insert-mode only.
- Session sidebar automatically occupies 42 cells only above 120 terminal cells.
  It shows real context usage, session cost when reported, permissions and runs.
- Role blocks use shaded user rows with a left rule and inset; assistant markdown
  remains flat without bullets. Read/glob/grep calls use compact semantic rows;
  expanded reads show bounded actual output; other expanded calls and failures use
  native details. Actual FileDiff payloads split only above 120 content cells;
  narrower diffs keep the native unified presentation.
- Native incremental transcript, markdown, streaming, tool previews/folds, search,
  questions, plan review and daemon acknowledgments remain authoritative.

## Integration status

The inspector exercises 124 rendered frames with real key dispatch, color cells,
resize and state assertions. Loader tests cover the unchanged distributable
configuration in all hosts and record actual mode requests/completion priority.
This is not a claim that every matrix row is covered: optional auto-width home,
all question/plan variants, image rendering and provider-backed behavior remain
outside these fixtures; native question selection/rejection and plan review are
covered. Streaming text/tool/text order is checked during all five resize sizes,
using the native ordered streaming snapshot.
Current producers do not report LSP or aggregate session-file diffs; absent
telemetry is not invented. MCP, todo and repository status use actual snapshots;
repository dirty files are never labeled session edits.

## Reproduction / source

Reference: installed OpenCode **1.19.3**, GitHub tag `v1.19.3`, commit
`e3c4eb242585dcd77be1a867391b7c25fd47ce52`, anomalyco/opencode:

- `packages/tui/src/theme/assets/opencode.json` (dark colors)
- `packages/tui/src/routes/home.tsx` (75-column default prompt)
- `packages/tui/src/routes/session/sidebar.tsx` (42-column panel)
- `packages/tui/src/routes/session/permission.tsx` (approval choices)
- `packages/tui/src/config/keybind.ts` (Ctrl-X leader and keys)
- `packages/core/src/global.ts`, `flag/flag.ts` (isolation paths/flags)

Observed in authorized window 3 at 59×26: home, Ctrl-P commands, help dialog,
Ctrl-X m models, Ctrl-X t themes (opencode selected). Used `--pure`, an empty
environment plus isolated HOME/XDG/TMPDIR, disabled project config, model-list
fetch and autoupdate. No provider turn, credentials or global config was used.
Session/tool/approval details are source-backed, not claimed as live reference
observations. The reference process exited back to the idle shell.

## Tests

Exact files are loaded by engine daemon/session and UI acceptance tests:
`bbcargo test -p rb-engine -p rb-tui opencode_acceptance --locked`.

```sh
RB_UI_INSPECT_BINARY=/path/to/this/build/rustbucket python3 tests/fixtures/opencode/inspect.py
# Optional synthetic text/ANSI captures and color-cell JSON:
# RB_INSPECT_CAPTURE_DIR=/path/to/captures RB_INSPECT_OUTPUT=/path/to/frames.json
```

The memory-transport inspector renders synthetic home, transcript/tools, input,
search, palette, theme picker and approval scenes at 59×26, 80×24, 120×40,
121×40, 160×50 and a smaller approval safety size. It checks centering, the strict
sidebar breakpoint, actual input shading, leader dispatch, window/approval isolation,
multiline growth, narrow approval refusal and denial. It never connects to a
real daemon or proves provider completion/daemon authorization.
