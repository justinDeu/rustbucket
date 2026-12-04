-- The session half of the git plugin: the repository's status for the UI,
-- the diff for `/diff`, and the commit guidance section.
--
-- Every git run happens in a task of the session, never in a hook the turn
-- waits for. A run reads at most once per `refresh_interval_ms` for a
-- session, and a request that arrives meanwhile is answered by one more run
-- after the wait, so the last change is never left unseen.

local status = require("git.status")
local diff = require("git.diff")

local STATUS_TIMEOUT_MS = 5000
local STATUS_MAX_BYTES = 8 * 1024 * 1024
local DIFF_TIMEOUT_MS = 20000

-- Git asks nothing of a person here, and a prompt would hold the run to its
-- timeout.
local ENV = { GIT_TERMINAL_PROMPT = "0" }

-- The rows of the top-level sessions, by session id: `running` while a task
-- reads, `dirty` when a request came in meanwhile, `last` the status sent.
-- A child agent has no row, so its events change nothing.
local sessions = {}

-- Run git with `args`. A program that cannot start is `nil`, not an error.
local function git(args, extra)
  local spec = require("rb.util.tbl").extend({ cmd = "git", args = args, env = ENV }, extra)
  local ok, result = pcall(rb.process.run, spec)
  if not ok or result.timed_out or result.code == nil then
    return nil
  end
  return result
end

-- The status of the session's directory, `repo = false` outside a
-- repository, and nil when git gave no answer (not installed, or slower than
-- the timeout): the status already sent stands then.
local function read_status()
  local result = git({
    "-c",
    "core.fsmonitor=false",
    "--no-optional-locks",
    "status",
    "--porcelain=v2",
    "--branch",
  }, { timeout_ms = STATUS_TIMEOUT_MS, max_output_bytes = STATUS_MAX_BYTES })
  if not result then
    return nil
  end
  if result.code ~= 0 then
    return status.none()
  end
  return status.parse(result.stdout)
end

local function refresh(row)
  local now = read_status()
  if now == nil or status.same(now, row.last) then
    return
  end
  row.last = now
  rb.emit("status", now)
end

local function requester(interval)
  return function(id)
    local row = sessions[id]
    if not row then
      return
    end
    if row.running then
      row.dirty = true
      return
    end
    row.running = true
    rb.async.run(function()
      local ok, err = pcall(function()
        repeat
          row.dirty = false
          refresh(row)
          if interval > 0 then
            rb.async.sleep(interval)
          end
        until not row.dirty
      end)
      row.running = false
      if not ok then
        rb.log.debug("git status stopped", { error = tostring(err) })
      end
    end, { scope = "session" })
  end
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
  local head = git({ "rev-parse", "--verify", "--quiet", "HEAD" }, { timeout_ms = STATUS_TIMEOUT_MS })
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
  local request = requester(opts.refresh_interval_ms)
  local max_bytes = opts.diff_max_bytes

  rb.on("session.start", function(ctx)
    if ctx.source == "child" then
      return
    end
    sessions[ctx.session_id] = sessions[ctx.session_id] or {}
    request(ctx.session_id)
  end)

  rb.on("session.end", function(ctx)
    sessions[ctx.session_id] = nil
  end)

  -- A turn has settled the work tree.
  rb.on("turn.complete", function(ctx)
    request(ctx.session_id)
  end)

  -- A tool result may have changed the tree, and the turn goes on for a
  -- while: the dirty mark follows the edits as they happen.
  rb.on("message.added", function(ctx)
    local message = ctx.message
    if type(message) == "table" and tostring(message.role):lower() == "tool" then
      request(ctx.session_id)
    end
  end)

  -- The UI asks for a fresh read when its terminal gets focus back, which
  -- is when a change made in another terminal has most likely happened.
  rb.rpc.register("refresh", function(_, ctx)
    request(ctx.session_id)
    return {}
  end)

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
