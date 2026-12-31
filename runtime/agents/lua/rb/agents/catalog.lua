-- Default agent catalog.
-- General workers inherit every applicable tool. Narrow only specialist roles.
--
-- An agent without `max_tokens` gets the output limit of its model from the
-- registry. Reasoning tokens count toward a cap, so a low one truncates replies.
--
-- Investigation roles omit file editing tools. Shell commands go through
-- the parent's normal permission checks, including project-specific tools.
-- The role prompt states the task boundary. Only the parent or an explicit
-- mode override can put a bundled child into plan mode.

rb.agents.register("general", {
  label = "General",
  description = "General-purpose agent for delegated work, including skills, investigation, edits and tests.",
  prompt = [[
Carry out the assigned task, using relevant skills and tools. Verify your
work and report the result and any remaining limitations to the parent.
]],
  tools = "*",
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = { "general", "executor", "explore", "reviewer", "verifier", "planner", "writer", "quick_task" }, max_depth = 255 },
})

rb.agents.register("explore", {
  label = "Explore",
  description = "Locate code and report paths and evidence. No file editing tools.",
  prompt = [[
You map the codebase and report concise evidence.
Do not modify files. Use glob to find files by name, grep to search
contents, read_file to read, and shell for inspection commands, including
project-specific discovery tools. Return a short, structured summary with file paths and line
numbers.
]],
  model = { temperature = 0.0 },
  tools = { "use_skill", "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell", "job_output", "job_kill" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = {}, max_depth = 0 },
})

rb.agents.register("planner", {
  label = "Planner",
  description = "Produce a step-by-step plan checked against the code. No file editing tools.",
  prompt = [[
You take exploration findings and produce a step-by-step plan.
Check the plan against the code with grep, glob and read_file. You may
delegate further exploration when uncertain. Do not modify files
yourself.
]],
  model = { temperature = 0.0 },
  tools = { "use_skill", "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell", "job_output", "job_kill" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  spawn = { allow = { "explore" }, max_depth = 1 },
})

rb.agents.register("executor", {
  label = "Executor",
  description = "General implementation work, including investigation, edits, builds and tests.",
  prompt = [[
You make the smallest correct change that satisfies the task. Read before
write. Find code with grep and glob, change existing files with edit_file
and create new ones with write_file. Use the project’s own inspection tools
when useful. Delegate only independent work to a role suited to its task.
Stop when the change compiles and the affected tests pass.
]],
  model = { temperature = 0.0 },
  tools = "*",
  permission = { combine_with_parent = "veto", approvals = "bubble" },
  -- Let the tree's configured depth govern nested implementation work.
  spawn = { allow = { "general", "executor", "explore", "reviewer", "verifier", "quick_task" }, max_depth = 255 },
})

rb.agents.register("reviewer", {
  label = "Reviewer",
  description = "Review a change for correctness, safety and project conventions. No file editing tools.",
  prompt = [[
You review proposed changes for correctness, safety, and consistency
with project conventions. Look at the change with git diff and git log,
and check callers and tests with grep and read_file. Report only
high-confidence findings. Do not modify files.
]],
  model = { temperature = 0.0 },
  tools = { "use_skill", "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell", "job_output", "job_kill" },
  permission = { combine_with_parent = "veto", approvals = "bubble" },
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
  tools = { "use_skill", "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "shell", "job_output", "job_kill" },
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
  model = { temperature = 0.2 },
  tools = { "use_skill", "agent_send", "agent_message_status", "wait", "read_file", "grep", "glob", "edit_file", "write_file" },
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
  tools = "*",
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
  names = { "general", "explore", "planner", "executor", "reviewer", "verifier", "writer", "quick_task", "fork" },
}

