-- The default modes. The module returns their names.
local names = {}

local function mode(name, spec)
  rb.permissions.register_mode(name, spec)
  names[#names + 1] = name
end

mode("plan", {
  label = "Plan",
  description = "Investigate and submit a plan with exit_plan. Only read-only commands "
    .. "and writes to the plan file are allowed before approval.",
  default = "deny",
  -- An allow given in another mode must not open what this one closes.
  standing_allows = false,
  -- Shell calls here run with no one approving them, so git runs none of
  -- the programs the repository's own config names.
  repo_programs = false,
  rules = {
    "rule.allow-read-file",
    "rule.allow-preview-excalidraw",
    "rule.allow-grep",
    "rule.allow-glob",
    "rule.ask-path-scope-read",
    "rule.allow-job-output",
    "rule.allow-job-kill",
    "rule.allow-ask",
    "rule.allow-list-models",
    "rule.allow-spawn",
    "rule.allow-spawn-cancel",
    "rule.allow-wait",
    "rule.allow-agent-send",
    "rule.allow-agent-sessions",
    "rule.allow-agent-message-status",
    "rule.allow-agent-transcript",
    "rule.allow-loop-cancel",
    "rule.allow-monitor-cancel",
    "rule.allow-monitor-list",
    "rule.allow-monitor-register",
    "rule.allow-read-only-shell",
    "rule.deny-unknown-shell",
    "rule.allow-plan-file",
    "rule.deny-write-in-plan",
    "rule.ask-exit-plan",
    "rule.allow-mcp-read-only",
    "rule.ask-mcp-requires-user",
    "rule.deny-web-fetch-in-plan",
    "rule.deny-web-search-in-plan",
  },
})

mode("regular", {
  label = "Regular",
  description = "Read-only file tools run; ask before shell and writes",
  default = "ask",
  inherit_env = true,
  rules = {
    "rule.allow-read-file",
    "rule.allow-preview-excalidraw",
    "rule.allow-grep",
    "rule.allow-glob",
    "rule.allow-ask",
    "rule.ask-path-scope",
    "rule.allow-job-output",
    "rule.allow-job-kill",
    "rule.allow-list-models",
    "rule.allow-spawn",
    "rule.allow-spawn-cancel",
    "rule.allow-wait",
    "rule.allow-agent-send",
    "rule.allow-agent-sessions",
    "rule.allow-agent-message-status",
    "rule.allow-agent-transcript",
    "rule.allow-loop-cancel",
    "rule.allow-monitor-cancel",
    "rule.allow-monitor-list",
    "rule.allow-monitor-register",
    "rule.allow-exit-plan",
    "rule.ask-shell",
    "rule.allow-mcp-read-only",
    "rule.ask-mcp-requires-user",
  },
})

mode("auto", {
  label = "Auto",
  auto_review = require("rb.permissions.auto_review"),
  description = "Allow reads anywhere the deny list does not cover, skill loads, "
    .. "read-only shell and file-tool writes in the workspace; "
    .. "review the rest (builds and tests too, unless allow.dev_shell is on) "
    .. "against owner intent",
  default = "ask",
  -- Owner-approved session/project grants apply only after rules and tool
  -- checkpoints, so they cannot bypass explicit asks or denies.
  standing_allows = true,
  -- Tier 0 first: what these rules settle never waits for the reviewer.
  -- Everything else falls to the mode's default ask, which the reviewer
  -- judges, apart from the asks below that only the owner answers.
  rules = {
    "rule.allow-read-file",
    "rule.allow-preview-excalidraw",
    "rule.allow-grep",
    "rule.allow-glob",
    "rule.allow-use-skill",
    "rule.allow-use-skill-list",
    "rule.allow-ask",
    "rule.auto-allow-write-file",
    "rule.auto-allow-edit-file",
    "rule.allow-job-output",
    "rule.allow-job-kill",
    "rule.allow-list-models",
    "rule.allow-spawn",
    "rule.allow-spawn-cancel",
    "rule.allow-wait",
    "rule.allow-agent-send",
    "rule.allow-agent-sessions",
    "rule.allow-agent-message-status",
    "rule.allow-agent-transcript",
    "rule.allow-loop-cancel",
    "rule.allow-monitor-cancel",
    "rule.allow-monitor-list",
    "rule.allow-monitor-register",
    "rule.allow-read-only-shell",
    "rule.allow-exit-plan",
    "rule.allow-mcp-read-only",
    "rule.auto-allow-read-anywhere",
    "rule.ask-path-scope-write",
    "rule.ask-mcp-requires-user",
  },
})

mode("dangerous", {
  label = "Dangerous",
  description = "Allow by default; your own deny and ask rules and hooks still apply",
  default = "allow",
  -- Only a launch starts a session here: `--dangerous`, or your own
  -- `default_mode`. Every other session has no such mode.
  launch_only = true,
  inherit_env = true,
  rules = {
    "rule.ask-mcp-requires-user",
  },
})

return { names = names }
