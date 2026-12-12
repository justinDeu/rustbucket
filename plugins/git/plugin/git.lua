-- The session half of the git plugin: the diff for `/diff` and the commit
-- guidance section. The repository's status is the daemon's own
-- (`state.status.git`), not the plugin's.
--
-- Every git run happens in a task of the session, never in a hook the turn
-- waits for.

local diff = require("git.diff")

local HEAD_TIMEOUT_MS = 5000
local DIFF_TIMEOUT_MS = 20000

-- Git asks nothing of a person here, and a prompt would hold the run to its
-- timeout.
local ENV = { GIT_TERMINAL_PROMPT = "0" }

-- Run git with `args`. A program that cannot start is `nil`, not an error.
local function git(args, extra)
  local spec = require("rb.util.tbl").extend({ cmd = "git", args = args, env = ENV }, extra)
  local ok, result = pcall(rb.process.run, spec)
  if not ok or result.timed_out or result.code == nil then
    return nil
  end
  return result
end

-- The first line of git's complaint, for a message to the user.
local function complaint(result, fallback)
  for line in (result and result.stderr or ""):gmatch("[^\n]+") do
    local text = line:gsub("^fatal: ", ""):gsub("^error: ", "")
    if text:match("%S") then
      return text
    end
  end
  return fallback
end

-- Run `git diff` for `/diff` with the user's words. Returns
-- `{ text, truncated }`, `{ empty = true }` or `{ error = message }`.
local function run_diff(args, max_bytes)
  local refused = diff.refused(args)
  if refused then
    return { error = "/diff does not pass " .. refused .. " to git." }
  end
  local head = git({ "rev-parse", "--verify", "--quiet", "HEAD" }, { timeout_ms = HEAD_TIMEOUT_MS })
  if not head then
    return { error = "Cannot run git." }
  end
  if head.code == 128 then
    return { error = "Not a git repository." }
  end
  local result = git(diff.argv(args, head.code == 0), {
    timeout_ms = DIFF_TIMEOUT_MS,
    max_output_bytes = max_bytes + 1,
  })
  if not result then
    return { error = "git diff did not finish." }
  end
  if result.code ~= 0 and result.code ~= 1 then
    return { error = complaint(result, "git diff failed.") }
  end
  local text, cut = diff.cap(diff.clean(result.stdout), max_bytes)
  if text == "" then
    return { empty = true }
  end
  return { text = text, truncated = cut or result.truncated == true }
end

rb.plugin.setup(function(opts)
  local max_bytes = opts.diff_max_bytes

  -- `/diff` of the UI asks here, so the text does not travel as a payload
  -- (a payload is capped at 64 KiB and the daemon keeps the last one).
  rb.rpc.register("diff", function(params)
    local args = type(params) == "table" and params.args or {}
    local result = run_diff(type(args) == "table" and args or {}, max_bytes)
    result.max_bytes = max_bytes
    return result
  end)

  -- The same for every client without the UI half: the text as a reply.
  rb.commands.register("diff", {
    description = "Show the uncommitted changes, or what git diff prints for your arguments",
    arg_hint = "[git diff arguments]",
    hidden = true,
    run = function(ctx)
      local result = run_diff(ctx.args, max_bytes)
      if result.error then
        ctx.reply(result.error)
      elseif result.empty then
        ctx.reply("No changes.")
      elseif result.truncated then
        ctx.reply(result.text .. "\n[cut at " .. max_bytes .. " bytes]")
      else
        ctx.reply(result.text)
      end
    end,
  })

  local guidance = opts.commit_guidance
  if type(guidance) == "string" and guidance:match("%S") then
    rb.prompt.register({
      id = "git.commit_guidance",
      band = "context",
      text = guidance:match("^%s*(.-)%s*$"),
    })
  end
end)
