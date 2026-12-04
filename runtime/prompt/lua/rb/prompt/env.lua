-- `core.env`: where the session runs. Rust probes the facts that
-- `rb.opt.prompt.env` asks for and hands them over as `ctx.env`; a fact
-- that is off is nil. The block is assembled once per session, so it says
-- that it goes stale.

local M = {}

M.STALE = "This block was captured when the session started and does not update. "
  .. "Run a command when you need the current branch, date, or time."

M.WORKTREE = "The working directory is a linked git worktree. Its files are here, and the "
  .. "repository's other worktrees are separate checkouts. Run commands from here."

function M.render(env)
  local lines = { "<env>", "Working directory: " .. env.cwd }
  local function add(label, value)
    if value ~= nil then
      lines[#lines + 1] = label .. ": " .. value
    end
  end
  add("Platform", env.platform)
  add("Architecture", env.arch)
  add("OS Version", env.os_version)
  if env.is_git ~= nil then
    add("Is git repo", env.is_git and "Yes" or "No")
  end
  add("Git branch", env.git_branch)
  add("Today's date", env.date)
  lines[#lines + 1] = "</env>"
  lines[#lines + 1] = M.STALE
  if env.is_worktree then
    lines[#lines + 1] = M.WORKTREE
  end
  return table.concat(lines, "\n")
end

function M.install()
  rb.prompt.core("core.env", {
    build = function(ctx)
      return M.render(ctx.env)
    end,
  })
end

return M
