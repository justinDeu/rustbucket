# permissions

The default permission policy, a runtime component. It registers `plan`,
`regular`, `auto` and the launch-only `dangerous`, their rules, and the catalogs of read-only and
development shell commands.

If no mode is registered (the component is off or broken), the session still
opens, in a built-in mode named `ask` that asks before every action and honors
no standing allow. An error diagnostic names the cause.

`regular` remains the shipped default. `auto` uses the independent reviewer
`openai-chatgpt` / `gpt-5.6-sol`, never the acting model by default.
Trusted callers can override `policy`,
`trusted_environment`, `provider`, `model`, `effort`, `timeout_ms`,
`max_input_bytes`, `max_output_tokens`, `max_response_bytes`,
`max_consecutive_denials`, `max_total_denials`, `max_provider_failures`, and
`recent_calls`. Partial
overrides retain
other defaults, including provider and model. An unknown/unavailable provider
fails review and defers to human approval; it does not select another provider.
No secret or
API key belongs in this configuration. A plugin enabling or changing review
needs `permission_allow`, including when the mode's default is `ask`. Auto
settles a first tier of calls with rules alone, before any review: the
read-only file tools, reads outside the workspace the read deny list does
not cover, `use_skill`, read-only shell commands the catalog
vouches for, dev-shell commands the dev catalog vouches for, workspace
writes and `exit_plan`. Protected configuration,
`.git` and `.rustbucket` writes, writes outside the workspace, sensitive reads and
`mcp.requires_user` still ask, rule or no rule. Its standing grants apply
only after explicit rules and tool checkpoints; they never override asks,
denies, hooks, protected configuration, path scope, or `mcp.requires_user`.
Limits (inclusive): `timeout_ms` 100–120000 (default 8000),
`max_input_bytes` 1024–262144 (65536), `max_output_tokens` 64–8192
(512), `max_response_bytes` 256–32768 (4096),
`max_consecutive_denials` 1–20 (3), `max_total_denials` 1–100
(20), `max_provider_failures` 1–10 (3), `recent_calls` 0–50 (12). `effort` is
one of `off`, `low`, `medium`, `high` (default `low`): it sets how much
reasoning the reviewer's model does before its verdict, where `off` answers
several times faster at some verdict quality. `policy`
must be nonempty
and at most 16384 bytes; `trusted_environment` holds at most 64
nonempty strings of at most 1024 bytes each.

Load order inside the component: the catalogs, then the rules, then the modes,
because the modes list rules by id.

The component also answers the UI's `/permissions` view (`rb.ui.permissions`
in the `ui` component) with two `rb.rpc.register` handlers: `rules` returns
`rb.permissions.effective()` (every rule in effect for the session, with its
source), and `prune { id }` returns `{ pruned = rb.permissions.prune(id) }`
(drops a card answer). The rules your config writes with
`rb.permissions.allow`, `ask` and `deny` are the host's, not this
component's: they hold whatever modes it registers.

## Modules

| Module | Returns |
|---|---|
| `rb.permissions.read_only_shell` | `{ entries }`, the classifiers it registered, by id (`command.ro-ls`) |
| `rb.permissions.dev_shell` | `{ entries }`, the dev classifiers it registered, by id (`command.dev-cargo-build`) |
| `rb.permissions.rules` | `{ ids }`, the rule ids it registered |
| `rb.permissions.modes` | `{ names }`, the modes it registered |

A plugin that allows a small read-only set in another mode reads `entries`
and reuses the specs without a copy.

## Options

Set hierarchical options in `init.lua`. `enabled` (default `true`) turns the
component off. The other keys are `default_mode`, `modes`, `protected` and
`read_deny`:

```lua
rb.opt.permissions = {
  enabled = true,
  default_mode = 'auto',
  modes = {
    auto = { reviewer = { provider = 'openai-chatgpt', model = 'gpt-5.6-sol' } },
  },
}
```

`protected` lists the path component names (`package.json`, `.env`) whose
writes Auto sends to the owner. Your assignment replaces the list; a project
or plugin can only add names. Files in the config and data dirs are protected
by location, not by this list.

`read_deny` lists path globs (`~/.ssh/**`, `**/.env`) whose reads outside
the workspace ask the owner in every mode, auto included: the default covers
ssh keys, gnupg, cloud credential directories, package manager credentials
and browser profiles. Your assignment replaces the list; a project or plugin
can only add globs. A shell command is judged as a command, not by the paths
it names.

Omitted fields retain current defaults/configuration. Reads return detached
snapshots; assign the whole option back after editing one. For example,
`rb.opt.permissions.modes.auto.reviewer.model = 'other'` does **not** persist;
use `rb.opt.permissions = { modes = { auto = { reviewer = { model = 'other' } } } }`
instead. Unknown keys, mode
names, incorrect types and out-of-range limits produce actionable config errors
(the loader reports errors without aborting an otherwise valid session).
Each assignment is atomic. Only registered modes can be configured.
`default_permission_mode` remains compatible, but an explicitly assigned
`rb.opt.permissions.default_mode` wins regardless of assignment order.
A saved or explicitly selected session mode still wins over configuration.
Session construction and `/reload` rebuild this configuration; reload preserves
the session's selected mode when it still exists.

`dangerous` has `launch_only = true`: a session registers it only when the
launch (`--dangerous`) or the user's own `default_mode` unlocks it, and every
other session has no such mode. Any mode may set `launch_only`, and
`inherit_env` (the mode's processes inherit the daemon's environment, minus
secret-looking names; `regular` and `dangerous` set it, a plugin needs
`permission_allow`).

Advanced `rb.permissions.register_mode(name, spec)` accepts `reviewer = { ... }`
with the same schema; legacy `auto_review` is also accepted, but not together
with `reviewer`. Options patch reviewer configuration without replacing rules,
standing allows or mode ownership. Later explicit registrations replace the
mode as before. Plugins need `permission_allow` to set permission options or
enable/change a reviewer; trusted workspace config follows existing trust checks.
No other global options are migrated to `rb.opt` here.

Patch rules separately from `init.lua`:

```lua
local dangerous = rb.permissions.get_mode("dangerous")
dangerous:deny({ id = "deny-git-push", when = { command = { program = "git", args = { "push" } } } })
```

## Grants and tags

The component holds `permission_allow`: its rules allow the read tools. It owns
the unprefixed tag families `effect.*` and `cmd.*`.
