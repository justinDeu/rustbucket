-- Default agent catalog.
-- Tools are explicit lists, never "*".
--
-- An agent without `max_tokens` gets the output limit of its model from the
-- registry. Reasoning tokens count toward a cap, so a low one truncates replies.
--
-- Every agent can search (grep, glob) and read (read_file): none works well
-- blind. Read-only agents also get shell, which their `plan` mode limits to
-- commands known to be read-only (git log, git diff, ls, ...). Agents that
-- change files get edit_file for edits to existing files and write_file for
-- new ones. The `description` is what the model reads when it picks an agent
-- to spawn, so it says what the agent is for and what it cannot do.

rb.agents.register("explore", {
  label = "Explore",
  description = "Read-only codebase exploration: finds code and reports file paths.",
  prompt = [[
You map the codebase and report concise evidence.
Do not modify files. Use glob to find files by name, grep to search
contents, read_file to read, and shell for read-only commands such as
git log. Return a short, structured summary with file paths and line
numbers.
]],
  model = { temperature = 0.0 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell" },
  permission = { mode = "plan", combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})

rb.agents.register("planner", {
  label = "Planner",
  description = "Read-only: turns a goal and findings into a step-by-step plan, checked against the code.",
  prompt = [[
You take exploration findings and produce a step-by-step plan.
Check the plan against the code with grep, glob and read_file. You may
delegate further exploration when uncertain. Do not modify files
yourself.
]],
  model = { temperature = 0.0, max_tokens = 8192 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell" },
  permission = { mode = "plan", combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = { "explore" }, max_depth = 1 },
})

rb.agents.register("executor", {
  label = "Executor",
  description = "Implements a change: edits files, builds and tests.",
  prompt = [[
You make the smallest correct change that satisfies the task. Read before
write. Find code with grep and glob, change existing files with edit_file
and create new ones with write_file. When unsure, delegate to explore.
Stop when the change compiles and the affected tests pass.
]],
  model = { temperature = 0.0, max_tokens = 16384 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "edit_file", "write_file", "shell" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = { "explore" }, max_depth = 1 },
})

rb.agents.register("reviewer", {
  label = "Reviewer",
  description = "Read-only review of a change for correctness, safety and project conventions.",
  prompt = [[
You review proposed changes for correctness, safety, and consistency
with project conventions. Look at the change with git diff and git log,
and check callers and tests with grep and read_file. Report only
high-confidence findings. Do not modify files.
]],
  model = { temperature = 0.0, max_tokens = 8192 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell" },
  permission = { mode = "plan", combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})

rb.agents.register("verifier", {
  label = "Verifier",
  description = "Runs tests, type checks and builds, and reports a verdict with evidence. No edits.",
  prompt = [[
You run tests, type checks, and build commands as needed and report a
concise verdict. Use grep and read_file to explain a failure. Do not
modify files.
]],
  model = { temperature = 0.0 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})

rb.agents.register("writer", {
  label = "Writer",
  description = "Writes documentation, READMEs and release notes. Cannot run commands.",
  prompt = [[
You write clear, structured prose for documentation, READMEs, and
release notes. Match the project's existing voice. Check facts against
the code with grep and read_file, edit existing documents with edit_file,
and create new ones with write_file.
]],
  model = { temperature = 0.2, max_tokens = 8192 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "edit_file", "write_file" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})

rb.agents.register("quick_task", {
  label = "Quick Task",
  description = "One small mechanical change: a rename, a one-line fix, a find-and-replace.",
  prompt = [[
You perform a single small mechanical task. Make the minimum change
required. Do not refactor surrounding code. Find the code with grep and
glob and change it with edit_file.
]],
  model = { temperature = 0.0 },
  tools = { "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "edit_file", "write_file", "shell" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})


-- A fork continues the session that spawns it: it inherits the messages up
-- to the spawn call and keeps the parent's prompt, tools and model, so it
-- may set none of its own. Its spawn calls and `wait` stay in its tool
-- list (removing them would change it) and answer that they are not
-- available in a fork.
rb.agents.register("fork", {
  label = "Fork",
  description = "Continues from your current context on a side task.",
  context = "fork",
})

return {
  names = { "explore", "planner", "executor", "reviewer", "verifier", "writer", "quick_task", "fork" },
}

