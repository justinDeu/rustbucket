# permissions

The default permission policy, a runtime component. It registers `plan`,
`regular`, `auto` and the launch-only `dangerous`, their rules, and the catalogs of read-only and
development shell commands.

In `plan`, the interactive lead must submit a nonempty plan with `exit_plan`
for approval. A reply that stops short gets one reminder. The turn reports
an error if the model still finishes without submitting the plan. Headless
runs can return the plan as text. A child of a planning session inherits
its tool restrictions and returns its assigned result to the lead.

If no mode is registered (the component is off or broken), the session still
opens, in a built-in mode named `ask` that asks before every action and honors
no standing allow. An error diagnostic names the cause.

`auto` is the default mode, and it has no default reviewer. It runs only
once the user names the reviewer's `provider` and `model` (`/settings`,
Auto review, or `rb.opt.permissions.modes.auto.reviewer` in `init.lua`):
models behave differently, and nothing guesses which one reviews. Until then
a session that would open in `auto` (the default, a `default_mode`, or the
mode a resumed session saved) opens in `regular` and the UI says why. The
fallback is not saved as the session's choice: a reload or a later session
that finds the reviewer named runs in `auto`, unless the user picked another
mode meanwhile. A switch to `auto` without one is refused with the same
reason, and so is a start mode a headless client asks for. Any mode with a
reviewer works the same way. Trusted callers can
override `policy`,
`trusted_environment`, `provider`, `model`, `effort`,
`max_input_bytes`, `max_output_tokens`, `max_response_bytes`,
`max_consecutive_denials`, `max_total_denials`, `max_provider_failures`,
`max_attempts`, `retry_base_ms`, `retry_max_ms`, `idle_timeout_ms` and
`recent_calls`. Partial
overrides retain
the other defaults. A named provider or model that cannot be set up (unknown,
no sign-in or key) fails each review and defers to human approval with that
cause on the card; it does not select another provider.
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
Limits (inclusive): `max_input_bytes` 1024–262144 (65536), `max_output_tokens` 64–8192
(512), `max_response_bytes` 256–32768 (4096),
`max_consecutive_denials` 1–20 (3), `max_total_denials` 1–100
(20), `max_provider_failures` 1–10 (3), `max_attempts` 1–5 (3),
`retry_base_ms` 0–60000 (1000), `retry_max_ms` 0–300000 (10000, at least
`retry_base_ms`), `idle_timeout_ms` 1000–120000 (10000), `recent_calls` 0–1000 (200, a cap: the calls fill what
room the owner's messages and the call leave, newest first). `effort` is
one of `off`, `low`, `medium`, `high` (default `low`): it sets how much
reasoning the reviewer's model does before its verdict, where `off` answers
several times faster at some verdict quality. `policy`
must be nonempty
and at most 16384 bytes; `trusted_environment` holds at most 64
nonempty strings of at most 1024 bytes each.

The reviewer has no total timeout: a reply that keeps streaming is never
cut. It has a stall timeout of its own, `idle_timeout_ms` (10 s by
default), set on each of its requests in place of the transport's idle
timeout (`rb.opt.transport.stream_idle_timeout_secs`, 600 s by default,
which the agent's requests keep). Like that one it covers the wait for the
response head as well as gaps in the stream, and it is rounded up to whole
seconds. One review asks the reviewer at most `max_attempts`
times. Every failed attempt counts: that stall timeout, a transport or HTTP
error, a rate limit or a server error, an invalid or incomplete reply, a
request too long for the model. A verdict ends the review. Between
attempts it waits `retry_base_ms`, doubling each time, or longer if the provider's
`retry-after` requests it, both capped at `retry_max_ms`. Its requests run none of the
transport's own retries (`rb.opt.transport.max_retries`), so a provider
set to retry many times for the agent does not hold a review up. When
every attempt fails, the call goes to the owner, and the transcript says
so: `Auto review with <provider>/<model> failed 3 times (timeout, HTTP
429, timeout). Asking you instead.` The circuit pausing reviews and
resuming them gets one line each, and a skipped call none.

The shipped `policy` authorizes routine development in the workspace, and
calls two more kinds of work routine when they serve the task: reading from
the network (a plain GET or HEAD with curl, wget or a fetch tool, with no
credentials and no local data sent, the response printed or saved under a
temporary directory, and reading what came back) and scratch files in a
temporary directory. Bringing network content into the workspace (saving it
there, or copying, moving, extracting, patching or linking it in from a
temporary directory) is not routine: the reviewer judges it from the call
and the recent calls. Data in a URL (an
encoded or opaque query, path or subdomain) counts as sent, unless the owner
gave that value or a fetched page showed it (a commit sha, a release asset
id, a UUID from the docs). A download tool may send stored credentials, and
a delete through an unchecked variable is not routine. Uploads, requests
that send data or carry credentials, running downloaded content, pushing,
publishing, deploying and deleting outside temporary directories stay
denied or deferred unless the owner's intent covers them. A network request
never counts as read-only after a message that is not the owner's.

The review request fits the smaller of `max_input_bytes`, which bounds
cost and latency on every gated call, and what the reviewer's model can
read: its context window from the model catalog (a Lua override, then what
the provider serves, then the registry), less the reply, a reasoning
allowance for `effort` and a margin, at 2.5 bytes a token. A model with no
known window gets `max_input_bytes` alone. A model that still refuses the
request as too long gets one more try at half the budget, then the call
goes to the owner with that cause.

`paths_written_this_turn` tells the reviewer what a build or test may run:
files the file tools wrote, and files a shell line wrote by redirection,
`tee`, a copy, `dd` or a download, since a reviewed shell call last ran. A
run clears them, so an edit and build cycle stays quiet. Past 64 files the
list keeps the newest and counts the rest.

The reviewer reads every owner message of the session, newest first: a
kind of action the owner approved earlier stays approved until the owner
takes it back. When the messages outgrow `max_input_bytes`, the earlier
ones are cut short, then the oldest leave, and the reviewer then defers
pushing, publishing, deploying, deleting, workspace-destructive actions
(`git reset --hard`, `git clean`, `rm -r`) and calls that send data or
change state outside the workspace: what was cut may have restricted them.
The call is never cut. The latest message, when it alone is too long, keeps
its start and end with a marked cut in its middle. Writes outside the
workspace are a path checkpoint and never reach the reviewer.

A call the review does not settle goes to the owner with a reason whose
first line says what happened: `Auto review deferred:` and the reviewer's
own sentence, or, with no verdict, the cause (`the reviewer timed out (the
provider stream went silent; 3 attempts: timeout, HTTP 429, timeout)`, a
rate limit, a server error, a reviewer that could not be set up).
The second line names the reviewer and the permission reason. The approval
item carries the same as data (`auto_review`: the outcome, the cause code
and its words, the reviewer's sentence, the reviewer and the time), which
the card renders.

`max_provider_failures` failed reviews in a row open a circuit: calls then go
to the owner without a review, and their card says when the reviewer is
tried again. After 60 s the next call is a probe. A probe the reviewer
answers, with any verdict, closes the circuit. A probe that fails opens it
for another 60 s. The circuit is the session's: its turns and the calls it
serves to an MCP client share it, and it outlives a turn.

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

## Searching the web

Enable search by setting `BRAVE_SEARCH_API_KEY` in the daemon environment
and adding this option to your `init.lua`. Restart the daemon to pick up a
new environment variable. Keep the key out of the configuration file.

```lua
rb.opt.tools = { web_search = { enabled = true } }
```

`web_search` is off by default. It submits the explicit query and result
count to the [Brave Web Search API](https://api-dashboard.search.brave.com/api-reference/web/search/post)
and returns titles, URLs and short snippets. For example,
`{"query":"Rust parser release notes","count":3}` requests three results.
The default is five and the maximum is ten. Queries take one line with up
to 600 characters and 75 words. A call times out after 20 seconds, and the
tool rejects responses larger than 1 MiB.

In `regular` mode the approval card shows the query before sending it.
Check that the search terms are public. The tool adds no workspace files,
transcript or other context to the query, but the agent can propose terms
from the session. A session or project approval covers later searches.
`auto` uses the configured reviewer, `plan` denies search, and
`dangerous` lets it run without asking. Disabling `web_search` through
`rb.opt.tools.disabled` also removes it from the session.

Search snippets can be incomplete or outdated. Ask the agent to use
`web_fetch` to verify a page before citing it. Each fetch has its own
permission check. Search approval grants no access to the returned URLs.
