-- Every rule of the default modes. The module returns the ids it registered,
-- for a plugin that builds a mode from them.
local ids = {}

local function rule(spec)
  rb.permissions.register_rule(spec)
  ids[#ids + 1] = spec.id
end

-- This tool renders only the submitted JSON. It takes no path or URL.
rule({
  id = "rule.allow-preview-excalidraw",
  effect = "allow",
  when = { tool = "preview_excalidraw" },
})

rule({
  id = "rule.allow-read-file",
  effect = "allow",
  when = { tool = "read_file" },
})

rule({
  id = "rule.allow-grep",
  effect = "allow",
  when = { tool = "grep" },
})

rule({
  id = "rule.allow-glob",
  effect = "allow",
  when = { tool = "glob" },
})

rule({
  id = "rule.allow-use-skill-list",
  effect = "allow",
  when = { tag = "tool.use_skill.list" },
})

-- Loading a skill is a read of the user's own library, so auto runs it
-- without review. Listing was already free above.
rule({
  id = "rule.allow-use-skill",
  effect = "allow",
  when = { tool = "use_skill" },
})

-- The model's `ask` puts a question to the user; asking is not a side
-- effect, and the question card is the user's own say. Every mode lists
-- this rule: `dangerous` mode's default already allows it.
rule({
  id = "rule.allow-ask",
  effect = "allow",
  when = { tool = "ask" },
})

-- A file tool reaching outside the workspace roots. The engine asks about each
-- such directory as a request of its own (tool "path_scope"), apart from the
-- tool call, so allowing read_file or edit_file never opens a new directory.
-- Tags on the request: access.read or access.write, via.<tool>, and
-- path.sensitive when the read deny list (rb.opt.permissions.read_deny) or
-- the harness's own directories cover the path: no rule answers for those,
-- the owner does.
rule({
  id = "rule.ask-path-scope",
  effect = "ask",
  when = { tool = "path_scope" },
  reason = "path is outside the workspace",
})

rule({
  id = "rule.ask-path-scope-read",
  effect = "ask",
  when = { tool = "path_scope", tag = "access.read" },
  reason = "path is outside the workspace",
})

-- Auto mode reads anywhere: a read outside the workspace runs without a
-- card, unless the deny list or the harness's own directories mark the path
-- sensitive, in which case this rule stays off it and the owner answers.
rule({
  id = "rule.auto-allow-read-anywhere",
  effect = "allow",
  when = { tool = "path_scope", tag = "access.read", not_tag = "path.sensitive" },
})

-- The same mode still asks before it opens a directory outside the
-- workspace for writing.
rule({
  id = "rule.ask-path-scope-write",
  effect = "ask",
  when = { tool = "path_scope", tag = "access.write" },
  reason = "path is outside the workspace",
})

-- Reading and stopping a background job the session itself started. The
-- command was judged when it started, as any shell command is.
rule({
  id = "rule.allow-job-output",
  effect = "allow",
  when = { tool = "job_output" },
})

rule({
  id = "rule.allow-job-kill",
  effect = "allow",
  when = { tool = "job_kill" },
})

-- Child agents. authorize_spawn never gives a child a mode more permissive
-- than its parent's, and the child's own calls are judged in that mode, so
-- starting, waiting for and stopping one is safe in every mode.
for _, tool in ipairs({ "list_models", "spawn", "spawn_cancel", "wait", "agent_send", "agent_sessions", "agent_message_status", "agent_transcript" }) do
  rule({
    id = "rule.allow-" .. tool:gsub("_", "-"),
    effect = "allow",
    when = { tool = tool },
  })
end

-- Monitors. monitor_register judges its command against the session's mode
-- itself and refuses one the mode would not run without asking, since a
-- background check cannot ask.
for _, tool in ipairs({ "loop_cancel", "monitor_cancel", "monitor_list", "monitor_register" }) do
  rule({
    id = "rule.allow-" .. tool:gsub("_", "-"),
    effect = "allow",
    when = { tool = tool },
  })
end

-- A fetch reaches a host the user has not named. Regular mode has no rule for
-- it, so its default asks, and an allow rule such as
-- `when = { tool = "web_fetch", domain = "docs.rs" }` opens one host up front.
-- The session and project answers to the ask cover that host and no other.
-- Plan mode denies every fetch, whatever allow rules say: deny wins.
rule({
  id = "rule.deny-web-fetch-in-plan",
  effect = "deny",
  when = { tool = "web_fetch" },
  reason = "web access is blocked in plan mode",
})

-- A search sends the query to Brave. Keep standing approvals from
-- other modes and ordinary allow rules out of a planning session.
rule({
  id = "rule.deny-web-search-in-plan",
  effect = "deny",
  when = { tool = "web_search" },
  reason = "web access is blocked in plan mode",
})

rule({
  id = "rule.ask-shell",
  effect = "ask",
  when = { tool = "shell" },
  reason = "shell command requires approval",
})

-- Shell commands the read-only catalog vouches for (read_only_shell.lua).
-- Plan and auto mode list this rule: regular mode asks before every shell
-- call.
rule({
  id = "rule.allow-read-only-shell",
  effect = "allow",
  when = { tag = "effect.read_only" },
})

-- Auto tier 0, off by default: development commands the dev catalog vouches
-- for (dev_shell.lua) — builds, tests and the checks that run them. Auto
-- lists this rule only when `rb.opt.permissions.modes.auto.allow.dev_shell`
-- is true or a list of programs; otherwise the reviewer judges them, with the
-- `effect.dev` tag as context. Plan mode never lists it: a dev command
-- writes, and only the read-only catalog runs there.
rule({
  id = "rule.auto-allow-dev-shell",
  effect = "allow",
  when = { tag = "effect.dev" },
})

-- Auto tier 0: a write by the built-in file tools inside the workspace runs
-- without review. Only those two: a plugin tool that declares category
-- "write" goes to the reviewer. The scope gate still asks about every path
-- outside the roots, and protected configuration (`.git`, `.rustbucket`, the harness
-- dirs and the names `rb.opt.permissions.protected` lists) still asks, so
-- these rules never cover those. `rb.opt.permissions.modes.auto.allow
-- .workspace_write = false` drops both.
rule({
  id = "rule.auto-allow-write-file",
  effect = "allow",
  when = { tool = "write_file", tag = "category.write" },
})

rule({
  id = "rule.auto-allow-edit-file",
  effect = "allow",
  when = { tool = "edit_file", tag = "category.write" },
})

-- Every shell command the catalog does not vouch for. `not_tag` keeps this
-- rule off read-only commands: deny beats allow, so a rule on plain
-- `tool = "shell"` would override rule.allow-read-only-shell.
-- The reason is the tool result the model reads, so it says how to get
-- unstuck.
rule({
  id = "rule.deny-unknown-shell",
  effect = "deny",
  when = { tool = "shell", not_tag = "effect.read_only" },
  reason = "plan mode only runs shell commands known to be read-only: plain calls to "
    .. "programs like ls, cat, rg, find or git log, chained with | && || ; at most. "
    .. "No writing to files, no $(...) or $VAR, no programs that modify anything, "
    .. "no workdir other than the working directory. "
    .. "Use the grep, glob and read_file tools, or simplify the command.",
})

-- Plan mode writes one file, the session's plan. The engine tags a call
-- `plan.file` when every path it names is that file. A call that names it
-- and another file is not tagged, so it falls to the deny below.
rule({
  id = "rule.allow-plan-file",
  effect = "allow",
  when = { tag = "plan.file" },
})

-- Every other write. Deny beats allow, so `not_tag` keeps this rule off the
-- plan file. The reason is what the model reads: it says how to get unstuck.
rule({
  id = "rule.deny-write-in-plan",
  effect = "deny",
  when = { tag = "category.write", not_tag = "plan.file" },
  reason = "plan mode only writes the plan file. Do not change anything else: "
    .. "describe the change in the plan, then call exit_plan so the user can approve it.",
})

-- The way out of plan mode is the user's decision, every time.
rule({
  id = "rule.ask-exit-plan",
  effect = "ask",
  -- A checkpoint: no allow in config and no card answer settles it.
  checkpoint = true,
  when = { tool = "exit_plan" },
  reason = "the plan needs your approval",
})

-- Outside plan mode exit_plan has nothing to ask: the call runs and says it
-- did nothing.
rule({
  id = "rule.allow-exit-plan",
  effect = "allow",
  when = { tool = "exit_plan" },
})

-- MCP tools. Every call asks in regular mode and is denied in plan mode, by
-- the modes' defaults: an MCP tool can do anything. Requests carry the tags
-- `mcp` and `mcp.server.<name>`, so a rule can cover one server.
--
-- A tool of a server the user trusts (`"trustAnnotations": true` in their
-- own mcp.json, never a project file) that says it only reads runs without
-- asking, in plan mode too.
rule({
  id = "rule.allow-mcp-read-only",
  effect = "allow",
  when = { tag = "mcp.hint.read_only" },
})

-- A tool that marks itself as needing the user
-- (`anthropic/requiresUserInteraction`) asks on every call, in every mode.
rule({
  id = "rule.ask-mcp-requires-user",
  effect = "ask",
  checkpoint = true,
  when = { tag = "mcp.requires_user" },
  reason = "this MCP tool asks for the user on every call",
})

return { ids = ids }
