# prompt

The text of the system prompt. Rust assembles the prompt: the three bands,
their order, the cache rule, the walk that finds instruction files and the
probes that find the environment. What the model reads is this component's.
It defines the core sections, at the runtime's rank, so your files replace
or remove them like any other section.

| Section | Band | What it holds | Where |
| --- | --- | --- | --- |
| `core.base.identity` … `core.base.communicating` | role | the base prompt of a top-level session, in eight sections | `prompts/<name>.md` |
| `core.subagent` | role | the contract a child agent runs under | `prompts/subagent.md` |
| `core.reminders` | role | what a `<reminder>` note is, last in the band | `prompts/reminders.md` |
| `core.instructions` | context | the `AGENTS.md` and `CLAUDE.md` files | `rb/prompt/instructions.lua`, `prompts/instructions.md` |
| `core.env` | env | the working directory, platform, git and date | `rb/prompt/env.lua` |
| `core.compact` | none | the prompt of the request that writes a compaction summary | `rb/prompt/compact.lua`, `prompts/compact.md` |

It also registers `/compact`.

## Options

`rb.opt.prompt` holds the component's options beside the session's say in
the prompt (`remove`, `use`, `owner`, `max_total_bytes`).

| Option | Default | What it does |
| --- | --- | --- |
| `enabled` | `true` | Load the component. Off, the built-in copy stands in (see below) |
| `instruction_files` | `{ "AGENTS.md", "CLAUDE.md" }` | The names tried in each directory, the first that exists wins. Your config only |
| `global_instruction_file` | `"AGENTS.md"` | The file read from the config directory. Your config only |
| `instructions.max_file_bytes` | `32768` | Most bytes kept of one file, 1 to 262144 |
| `instructions.max_total_bytes` | `65536` | Most bytes kept of all files, 1 to 262144. The files closest to the working directory keep theirs first |
| `env.git` | `true` | Whether the directory is a git checkout, its branch, and whether it is a linked worktree |
| `env.date` | `true` | The local date |
| `env.platform` | `true` | The platform, the architecture and the kernel |

A fact that is off is not probed: `env = { git = false }` runs no `git`.

```lua
rb.opt.prompt = {
  instructions = { max_file_bytes = 65536, max_total_bytes = 131072 },
  env = { date = false },
}
```

A project's `.rustbucket/init.lua` may set every option but the two file names: the
walk reaches your home directory and the files go into the prompt with no
tool call, so a project does not choose them.

## Replace or remove a core section

Your `init.lua` or a trusted project's replaces a core section with text or
a builder, and removes one. The rest of the prompt keeps its bytes.

```lua
rb.prompt.replace("core.base.identity", { text = "You are Probe, a careful coding agent." })
rb.opt.prompt.remove = { "core.base.delegating" }
-- The base prompt as one text of yours, as SYSTEM.md does:
rb.prompt.replace("core.base", { text = "..." })
```

A builder of `core.env` or `core.instructions` gets what Rust found,
whoever wrote the builder, so yours reformats without probing again. Only
the runtime's own builder of `core.compact` gets `ctx.read_file`: it reads
your config directory, which a replacement reaches through its own `fs`
capability instead. The function works while the builder runs, and refuses
once it returned.

| Section | `ctx` field | What it is |
| --- | --- | --- |
| `core.env` | `ctx.env` | `cwd`, `platform`, `arch`, `os_version`, `is_git`, `git_branch`, `is_worktree`, `date`. A fact that is off is nil |
| `core.instructions` | `ctx.instructions` | The files the walk kept, most general first: `path`, `content`, `size` (on disk), `truncated` |
| `core.compact` | `ctx.read_file(name)` | The runtime's builder only. The text of the `.md` file `name` from the trusted project's `.rustbucket/`, then the config directory, and `"project"` or `"user"`; nil when neither has it |

```lua
rb.prompt.replace("core.env", {
  build = function(ctx)
    return "<env>\nWorking directory: " .. ctx.env.cwd .. "\n</env>"
  end,
})
```

A builder runs again only when its context changes, so the same facts cost
no call. `core.compact` is replaced, never removed: a summary needs a prompt.
`core.instructions` is protected from plugins, since it carries the trust
boundary of the walk; your files may still replace it.

A plugin replaces a section only under an approved `prompt_replace` grant
naming it, with a `prompts/*.md` file. A plugin named `prompt` takes the
component's place, and may then define the core sections itself with
`rb.prompt.core(id, { text | file | build })` from its own code: a call
from your file or another plugin through its module defines nothing. The
`core.base.*` sections follow in the order it defines them, and a core
section it leaves out stays out.

## When the component is off or failed

The prompt never goes without its text, and Rust's built-in copy of the
same files stands in, in three cases:

- `rb.opt.prompt.enabled = false`, or a component that defined no
  `core.base.*` section: every core section is the built-in copy, the bytes
  this component makes by default. The load reports an error for the
  `prompt` component.
- The runtime's copy failed partway, after defining some of its sections:
  the built-in copy fills each one it left out, so no prompt goes without
  `core.base.safety` or the instruction files. The load names the missing
  ones in an error. A plugin that replaces the component is not filled in.
- A builder of the runtime's copy (`core.instructions`, `core.env`,
  `core.compact`) fails or runs past the 5 s every builder shares: its
  section is the built-in copy for that assembly, the daemon log says so as
  an error, and the session's clients get an error notice once per
  assembly. A builder of yours that fails leaves its section out.

Without the component there is no `/compact` command. Compaction itself
still runs, with the built-in summary prompt or your `COMPACT.md`. A
`rb.commands.disable("compact")` of yours then switches nothing off and
says so as an info diagnostic.

## /compact

`/compact [instructions]` summarizes the older part of the conversation. The
words tell the summary what to keep. The command runs on the session's Lua
actor. When it fails, or the actor does not answer within 5 s, the built-in
compaction runs in its place with your words and the summary prompt Rust
falls back to, so a full context can always shrink. A `compact` command of your own,
registered in `init.lua`, stands in its place. A command of yours compacts
with `ctx.compact({ focus = ..., instructions = ... })`. The focus comes
first, then the instructions, and a `compact.before` hook's instructions
follow both.
