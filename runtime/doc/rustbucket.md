# rustbucket

A runtime component that ships skills about RustBucket and a helper to
register an external ACP agent as a tool. See `rustbucket doc acp` for
`require("rb.acp").register` and the stdio commands. Its skills live in
`runtime/rustbucket/skills/` and are read from the binary.

## Skills

| Skill | What it does |
|---|---|
| `rustbucket:configure` | Changes your config when you ask the agent to change how rustbucket looks or behaves: keymaps, the status line, themes, layouts, providers and models, permissions, plugins, the prompt and the `rb.opt` options. It edits your files in the config directory and never the runtime |

The session's skill list names them, so the agent loads one with `use_skill`
when a request matches. You can run one yourself: `/configure bind Ctrl-B
to the sidebar`. The short name works while no other skill has it.

The skill reads the docs with `rustbucket doc`, which prints the runtime's
docs, the bundled plugins' docs and any file the binary ships, and names your
config directory and the directory of the Lua API stubs.

## Skills that ship in the binary

Every runtime component and bundled plugin may ship skills in a `skills/`
directory, named `<component>:<name>`. They rank lowest. A skill of yours
named `configure` (`~/.config/rustbucket/skills/configure/SKILL.md`, a
project's `.rustbucket/skills/configure/`, or a directory you add with
`rb.skills.register_root`) hides `rustbucket:configure`. To change the shipped
skill, copy it there and edit it: `rustbucket doc
runtime/rustbucket/skills/configure/SKILL.md` prints it.

## Options

`rb.opt.rustbucket = { enabled = false }` turns the component off, and its
skills with it.
