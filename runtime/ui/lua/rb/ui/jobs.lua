-- Live shell output, background jobs: the tail under a running tool call,
-- the card for a job or a background agent that ended, the status line count
-- and /jobs.

local clock = require("rb.ui.job_clock")
local visible = require("rb.ui.visible")

local LIVE_TAIL_SHOWN = 8

-- Truncate to `max` display codepoints, appending an ellipsis when cut.
local function truncate_chars(s, max)
  s = tostring(s)
  local count = utf8.len(s)
  if not count or count <= max then
    return s
  end
  local out = {}
  local i = 0
  for _, cp in utf8.codes(s) do
    i = i + 1
    if i > max then
      break
    end
    out[#out + 1] = utf8.char(cp)
  end
  return table.concat(out) .. "…"
end

-- The last lines a running command wrote, under the call's own card. The
-- daemon's final result replaces it when the command ends. `block` is one
-- entry of `state.transcript.streaming.live_output`; `ctx.width` is the
-- width the rows will wrap to.
rb.ui.renderer.register("content.live_output", {
  label = "Live output",
  render = function(block, ctx)
    local lines = {}
    for _, line in ipairs(block.lines or {}) do
      lines[#lines + 1] = line
    end
    if type(block.partial) == "string" and block.partial ~= "" then
      lines[#lines + 1] = block.partial
    end
    if #lines == 0 then
      return nil
    end
    local width = (type(ctx) == "table" and tonumber(ctx.width)) or 80
    local room = math.max(8, width - 8)
    local first = math.max(1, #lines - LIVE_TAIL_SHOWN + 1)
    local children = {}
    local function add(text, style)
      local gutter = (#children == 0) and "  ⎿ " or "    "
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = gutter, style = "body.dim" },
          { text = text, style = style or "body.dim" },
        },
      }
    end
    if block.skipped == true or first > 1 then
      add("…", "body.dim")
    end
    for idx = first, #lines do
      add(truncate_chars(lines[idx], room), "body.dim")
    end
    return { kind = "card", style = "ui.tool.output", children = children }
  end,
})

local function status_phrase(block)
  local status = block.status
  if status == "exited" then
    return "exited (code " .. tostring(block.exit_code or "?") .. ")", (block.exit_code == 0) and "ui.tool.glyph.ok" or "ui.tool.output.err"
  elseif status == "signaled" then
    return "ended by signal " .. tostring(block.signal or "?"), "ui.tool.output.err"
  elseif status == "killed" then
    return "stopped", "body.dim"
  end
  return tostring(status or "ended"), "body.dim"
end

-- A background job ended and woke the model. Shown where the notice sits in
-- the transcript: what ended, how, and the tail of its output.
rb.ui.renderer.register("content.job_notice", {
  label = "Job notice",
  render = function(block, ctx)
    local phrase, style = status_phrase(block)
    local children = {
      {
        kind = "line",
        spans = {
          { text = "● ", style = style },
          { text = "Job ", style = "body.em" },
          { text = tostring(block.id or "?"), style = "body.em" },
          { text = " " .. phrase .. " after " .. clock.format(block.elapsed_seconds), style = "body.dim" },
        },
      },
      {
        kind = "line",
        spans = {
          { text = "  ⎿ ", style = "body.dim" },
          { text = "$ ", style = "ui.tool.prompt" },
          { text = truncate_chars((tostring(block.command or ""):gsub("%s+", " ")), 100), style = "ui.tool.cmd" },
        },
      },
    }
    local out = block.last_output
    if type(out) == "string" and out ~= "" then
      local rows = {}
      for line in (out .. "\n"):gmatch("(.-)\n") do
        rows[#rows + 1] = line
      end
      while #rows > 0 and rows[#rows]:match("^%s*$") do
        rows[#rows] = nil
      end
      local shown = math.min(#rows, 4)
      for idx = #rows - shown + 1, #rows do
        children[#children + 1] = {
          kind = "line",
          spans = {
            { text = "    ", style = "body.dim" },
            { text = truncate_chars(rows[idx], 160), style = "body.dim" },
          },
        }
      end
    end
    return { kind = "card", style = "ui.tool.output", children = children }
  end,
})

-- A child agent started in the background ended and woke the model: which
-- agent, how it ended and the head of its reply.
rb.ui.renderer.register("content.agent_notice", {
  label = "Agent notice",
  render = function(block, ctx)
    local status = tostring(block.status or "completed")
    local phrase, style = "finished", "ui.tool.glyph.ok"
    if status == "failed" then
      phrase, style = "failed", "ui.tool.output.err"
    elseif status == "cancelled" then
      phrase, style = "was cancelled", "body.dim"
    end
    local children = {
      {
        kind = "line",
        spans = {
          { text = "● ", style = style },
          { text = require("rb.ui.agent_focus").name(block.focus or block.agent), style = "body.em" },
          { text = " " .. phrase .. " after " .. clock.format(block.elapsed_seconds), style = "body.dim" },
        },
      },
    }
    local out = block.output
    if type(out) == "string" and out ~= "" then
      local shown = 0
      for line in (out .. "\n"):gmatch("(.-)\n") do
        if shown == 4 then
          break
        end
        if not line:match("^%s*$") then
          shown = shown + 1
          children[#children + 1] = {
            kind = "line",
            spans = {
              { text = (shown == 1) and "  ⎿ " or "    ", style = "body.dim" },
              { text = truncate_chars(line, 160), style = "body.dim" },
            },
          }
        end
      end
    end
    return { kind = "card", style = "ui.tool.output", children = children }
  end,
})


-- Running background jobs, next to the status: how many, and how long the
-- one that started first has run. Nothing when none run. The clock needs a
-- frame each second while a job runs.
rb.ui.statusline.segment("jobs", {
  render = function(state)
    local jobs = state.jobs
    local running = jobs and tonumber(jobs.running_count) or 0
    if running == 0 then
      return nil
    end
    local text = "jobs:" .. tostring(running)
    local oldest = clock.longest_running(state)
    if oldest then
      text = text .. " " .. clock.format(clock.elapsed(oldest))
    end
    rb.ui.request_redraw_after(1000)
    return { text = text, style = "status.warn" }
  end,
})

local M = {}

-- The window that is open, so a second /jobs brings it forward.
local open_view

-- A restart is daemon-wide. Reuse the owner's wait report, which names
-- the session that can stop each job. Never pretend to own its log.
local blockers = {}
local function swap_changed(event)
  blockers = {}
  for _, item in ipairs(event.wait or {}) do
    if item.kind == "job" and item.id and item.session and item.session ~= "" then
      blockers[item.id] = {
        id = item.id, command = item.title, status = "running", started_at = item.since,
        restart_owner = item.session,
      }
    end
  end
  if open_view and open_view:is_mounted() then open_view:redraw() end
end
for _, phase in ipairs({ "requested", "waiting", "switching", "committed", "cancelled", "rolled_back" }) do
  rb.ui.on("daemon.swap." .. phase, swap_changed)
end

-- Bytes read from the end of a log for its tail, and the most rows a tail
-- takes in the view.
local TAIL_BYTES = 8192
local TAIL_ROWS = 8
-- Rows the list keeps whatever the detail wants: its header, three jobs.
local LIST_ROWS = 4

local function size_text(bytes)
  bytes = tonumber(bytes) or 0
  if bytes == 0 then
    return "empty"
  elseif bytes < 1024 then
    return string.format("%d B", bytes)
  elseif bytes < 1048576 then
    return string.format("%.1f KiB", bytes / 1024)
  end
  return string.format("%.1f MiB", bytes / 1048576)
end

-- Collapse whitespace so a multi-line command takes one row.
local function one_line(text)
  return (tostring(text or ""):gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
end

-- What a job's output holds as one row of text: the last carriage return
-- wins (a progress bar redraws itself), escape sequences and other controls
-- are dropped, and a tab is four spaces.
local function clean(line)
  line = line:match("([^\r]*)\r*$") or line
  line = line:gsub("\27%[[%d;?]*[ -/]*[@-~]", ""):gsub("\27%][^\7\27]*[\7\27]\\?", "")
  line = line:gsub("\t", "    "):gsub("[%z\1-\8\11-\31\127]", "")
  return visible(line)
end

---The last `count` lines of a log file and its size in bytes. Only the final
---`TAIL_BYTES` are read, so a log of any size costs the same.
---@param file file* open for reading
---@param count integer
---@return string[] lines the last `count` lines, oldest first
---@return integer size bytes in the file
function M.tail_of(file, count)
  local size = file:seek("end") or 0
  local from = math.max(0, size - TAIL_BYTES)
  file:seek("set", from)
  local data = file:read("a") or ""
  if from > 0 then
    -- The cut fell inside a line: drop what is left of it.
    data = data:gsub("^[^\n]*\n", "", 1)
  end
  local lines = {}
  for line in (data .. "\n"):gmatch("(.-)\n") do
    lines[#lines + 1] = line
  end
  while #lines > 0 and lines[#lines]:match("^%s*$") do
    lines[#lines] = nil
  end
  local first = math.max(1, #lines - count + 1)
  local out = {}
  for at = first, #lines do
    out[#out + 1] = clean(lines[at])
  end
  return out, size
end

---The tail of the log at `path`, or nil when there is no such file. The
---daemon writes the log on this machine, so the view reads it itself. A spec
---replaces this function.
---@param path string
---@param count integer
---@return string[]? lines
---@return integer? size
function M.read_tail(path, count)
  local file = io.open(path, "rb")
  if not file then
    return nil
  end
  local ok, lines, size = pcall(M.tail_of, file, count)
  file:close()
  if not ok then
    return nil
  end
  return lines, size
end

-- Whether a command sends its output somewhere of its own: a redirection or
-- `tee`. `2>&1` and `>&2` only join the two streams.
local function redirects(command)
  local text = tostring(command or ""):gsub("%d*>&%d+", ""):gsub("&>%s*/dev/null", "")
  return text:find(">", 1, true) ~= nil or text:find("%f[%w]tee%f[%W]") ~= nil
end

-- Running jobs first, then the finished ones, each group newest first.
local function display_order(items)
  local jobs = {}
  for _, job in ipairs(items or {}) do
    jobs[#jobs + 1] = job
  end
  local function ended(job)
    return job.status ~= "running"
  end
  table.sort(jobs, function(a, b)
    if ended(a) ~= ended(b) then
      return not ended(a)
    end
    return (a.started_at or 0) > (b.started_at or 0)
  end)
  return jobs
end

local function job_look(job)
  if job.status == "running" then
    return "●", "running", "ui.warn"
  elseif job.status == "exited" and job.exit_code == 0 then
    return "✓", "exit 0", "ui.ok"
  elseif job.status == "exited" then
    return "✗", "exit " .. tostring(job.exit_code or "?"), "ui.err"
  elseif job.status == "signaled" then
    return "✗", "signal " .. tostring(job.signal or "?"), "ui.err"
  end
  return "⊘", "stopped", "ui.muted"
end

-- The level of the badge that names a job's state.
local function level_of(job)
  if job.status == "running" then
    return "warn"
  elseif job.status == "exited" and job.exit_code == 0 then
    return "ok"
  elseif job.status == "killed" then
    return "info"
  end
  return "err"
end

local function jobs_of(state)
  local jobs = type(state) == "table" and state.jobs or nil
  return type(jobs) == "table" and jobs or {}
end

local function clock_of(seconds)
  return os.date("%H:%M:%S", seconds)
end

local function stamp_of(seconds)
  return os.date("%Y-%m-%d %H:%M:%S", seconds)
end

-- The rows of the table: one per job, running first.
local function job_rows(state, now)
  local rows = {}
  local items, seen = {}, {}
  for _, job in ipairs(jobs_of(state).items or {}) do
    seen[job.id] = true
    items[#items + 1] = job
  end
  for id, blocker in pairs(blockers) do
    if not seen[id] then items[#items + 1] = blocker end
  end
  for _, job in ipairs(display_order(items)) do
    local glyph, label, tone = job_look(job)
    rows[#rows + 1] = {
      id = job.id,
      glyph = glyph,
      name = tostring(job.id),
      state = job.restart_owner and "restart" or label,
      started = tonumber(job.started_at) and clock_of(job.started_at) or "",
      time = clock.format(clock.elapsed(job, now)),
      command = one_line(job.command),
      tone = tone,
      job = job,
    }
  end
  return rows
end

local function tone(row)
  return row.tone
end

-- Ask the daemon to stop the selected job. A job that already ended is left
-- alone. The row changes when the daemon's `JobUpdated` arrives.
local function stop(row, wctx)
  if not row then
    return nil
  end
  if row.job.status ~= "running" then
    rb.ui.notify({ text = tostring(row.job.id) .. " already ended" })
    return nil
  end
  rb.ui.notify({ text = "stopping " .. tostring(row.job.id) .. "…" })
  return wctx.ipc.request("KillJob", { session_id = row.job.restart_owner or wctx.session_id, job_id = row.job.id })
end

local function copy_path(row)
  if not row or row.job.restart_owner then
    return nil
  end
  local path = tostring(row.job.log_path or "")
  if rb.ui.clipboard.copy(path) then
    rb.ui.notify({ text = "copied " .. path })
  else
    rb.ui.notify({ text = "copy failed", level = "warn" })
  end
end

-- Hand the terminal to the editor on the job's log. The log is a file the
-- daemon wrote, so it reads like any other, and a job that never wrote has
-- no file to open.
local function open_log(row)
  if not row or row.job.restart_owner then
    return nil
  end
  local path = tostring(row.job.log_path or "")
  if not rb.ui.edit_file(path) then
    rb.ui.notify({ text = "no log file at " .. path, level = "warn" })
  end
end

---The lines over the table: how many run, how many ended.
---@param rows table[]
---@return rb.ui.kit.Line
function M.summary(rows)
  local text = rb.ui.kit.text
  local running = 0
  for _, row in ipairs(rows) do
    if row.job.status == "running" then
      running = running + 1
    end
  end
  local line = text.line()
  if running > 0 then
    local badge = text.badge(running .. " running", "warn")
    line:append(badge.text, badge.style)
    line:append("  ")
  end
  local ended = #rows - running
  if ended > 0 then
    line:append(ended .. " ended", "ui.muted")
  end
  return line
end

---The facts of a job as key and value lines `width` wide: its state and how
---long it took, when it started and ended, where it ran, the command, and
---the log. A running job says it has no time limit: the daemon sets none.
---@param job table a `JobInfo`
---@param width integer
---@param now integer? the wall clock, in unix seconds
---@param size integer? bytes the log holds now, when the caller read them
---@return rb.ui.kit.Line[]
function M.detail(job, width, now, size)
  local text = rb.ui.kit.text
  now = now or clock.now()
  local running = job.status == "running"
  local phrase = clock.outcome(job)
  local badge = text.badge(phrase, level_of(job))
  local took = clock.format(clock.elapsed(job, now))
  local fields = {
    { "status", { badge, { text = "  " .. took .. (running and " elapsed" or " total"), style = "ui.kv.value" } } },
  }
  if job.restart_owner then
    fields[#fields + 1] = { "session", visible(job.restart_owner) }
    fields[#fields + 1] = { "restart", "Waiting for this job · x stops it · /swap cancel keeps it running" }
  elseif running then
    fields[#fields + 1] = { "limit", "none · runs until it ends or you stop it", style = "ui.muted" }
  end
  if tonumber(job.started_at) then
    fields[#fields + 1] = { "started", stamp_of(job.started_at) }
  end
  if tonumber(job.finished_at) then
    fields[#fields + 1] = { "ended", stamp_of(job.finished_at) }
  end
  if type(job.cwd) == "string" and job.cwd ~= "" then
    fields[#fields + 1] = { "cwd", visible(job.cwd) }
  end
  -- A long command takes three rows at most.
  local room = math.max(16, width - 10) * 3
  fields[#fields + 1] = { "command", text.ellipsize(visible(one_line(job.command)), room) }
  if job.restart_owner then return text.kv_lines(fields, { width = width, key_width = 7 }) end
  fields[#fields + 1] = { "log", visible(tostring(job.log_path or "")) }
  fields[#fields + 1] = { "output", size_text(size or job.log_bytes) .. " in the log" }
  return text.kv_lines(fields, { width = width, key_width = 7 })
end

---The rows under the list's detail: the last lines the job wrote, or why
---there are none.
---@param job table
---@param lines string[]? what `read_tail` found; nil when the file is missing
---@param size integer? bytes in the log
---@param width integer
---@return rb.ui.kit.Line[]
function M.tail(job, lines, size, width)
  local text = rb.ui.kit.text
  local out = {}
  if lines and #lines > 0 then
    for _, line in ipairs(lines) do
      out[#out + 1] = text.line({
        { text = "  ", style = "ui.muted" },
        { text = text.ellipsize(line, math.max(8, width - 2)), style = "ui.muted" },
      })
    end
    return out
  end
  local why
  if lines == nil then
    why = "The log file does not exist yet."
  elseif redirects(job.command) then
    why = "The log is empty: the command redirects its own output (> or tee), so look at the file it writes."
  elseif job.status == "running" then
    why = "Nothing yet. The log holds the command's stdout and stderr."
  else
    why = "The command wrote nothing to stdout or stderr."
  end
  for _, line in ipairs(text.wrap(why, math.max(8, width - 2))) do
    line.spans[1] = line.spans[1] or { text = "" }
    table.insert(line.spans, 1, { text = "  " })
    for _, span in ipairs(line.spans) do
      span.style = span.style or "ui.muted"
    end
    out[#out + 1] = line
  end
  return out
end

---The nodes under the list for one job, sized to `height` rows: its facts, a
---rule, and as many of its last lines as fit.
---@param job table
---@param width integer
---@param height integer rows left under the list
---@param now integer?
---@return table[] boxes
function M.panel(job, width, height, now)
  local text = rb.ui.kit.text
  if job.restart_owner then return { text.stack(M.detail(job, width, now)) } end
  local lines, size = M.read_tail(tostring(job.log_path or ""), TAIL_ROWS)
  local facts = M.detail(job, width, now, size)
  local boxes = {}
  -- The rule takes a row of its own, and a tail needs one more than it shows.
  local keep = math.max(0, height - 1)
  while #facts > keep do
    facts[#facts] = nil
  end
  boxes[#boxes + 1] = text.stack(facts)
  local left = height - #facts - 1
  if left >= 2 then
    local shown = math.min(TAIL_ROWS, left)
    local tail = M.tail(job, lines, size, width)
    while #tail > shown do
      table.remove(tail, 1)
    end
    boxes[#boxes + 1] = text.rule(nil, { text = "output" })
    boxes[#boxes + 1] = text.stack(tail)
  end
  return boxes
end

---Open the view over `state.jobs`. It renders when a job event arrives, on
---a key, and once a second for the running times and the output.
---@return rb.ui.kit.Win
function M.open()
  local kit = rb.ui.kit
  if open_view and open_view:is_mounted() then
    open_view:focus()
    return open_view
  end
  local tbl = kit.Table.new({
    selectable = true,
    empty = "No background jobs. Ask the model to run something with run_in_background.",
    columns = {
      { key = "glyph", title = " ", style = tone },
      { key = "name", title = "job" },
      { key = "state", title = "state", style = tone },
      { key = "started", title = "started" },
      { key = "time", title = "time", align = "right" },
      { key = "command", title = "command", width = { grow = 1 }, style = "ui.muted" },
    },
  })
  local function selected(fn)
    return function(wctx)
      return fn((tbl:selected()), wctx)
    end
  end
  local win
  win = kit.Win.new({
    name = "jobs",
    style = "float",
    title = "jobs",
    redraw = "manual",
    refresh_ms = 1000,
    child = tbl,
    keys = {
      ["<CR>"] = selected(open_log),
      o = { selected(open_log), desc = "open log" },
      x = { selected(stop), desc = "stop" },
      d = selected(stop),
      ["<Del>"] = selected(stop),
      y = { selected(copy_path), desc = "copy log path" },
    },
    render = function(_, ctx)
      local area = ctx.area or {}
      local width = area.width or 80
      local height = area.height or 24
      local rows = job_rows(ctx.state, clock.now())
      tbl:set_rows(rows)
      local boxes = { M.summary(rows), { child = tbl, size = { grow = 1 } } }
      local row = tbl:selected()
      if row then
        boxes[#boxes + 1] = kit.text.rule(nil, { text = tostring(row.job.id) })
        -- The summary, the rule and the list's rows stay.
        for _, box in ipairs(M.panel(row.job, width, math.max(0, height - 2 - LIST_ROWS), clock.now())) do
          boxes[#boxes + 1] = box
        end
      end
      return kit.layout.col(boxes)
    end,
  })
  -- What the daemon sends about jobs changes the rows.
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "JobList", "JobUpdated" } })
  win:on("close", function()
    events:remove()
    if open_view == win then
      open_view = nil
    end
  end)
  open_view = win
  return win:mount()
end

local function open_jobs_view(ctx)
  M.open()
  -- A job that started before this client attached is in the daemon's list.
  return ctx.ipc.request("ListJobs", { session_id = ctx.session_id })
end

rb.ui.command.register("jobs", {
  group       = "Tools",
  description = "Show background jobs, or /jobs kill <id> to stop one",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = {
    { name = "action", required = false, complete = { "kill" } },
    { name = "id",     required = false },
  },
  run = function(ctx)
    local action = ctx.args[1]
    local id = ctx.args[2]
    if action == "kill" and id and id ~= "" then
      return ctx.ipc.request("KillJob", {
        session_id = blockers[id] and blockers[id].restart_owner or ctx.session_id,
        job_id     = id,
      })
    end
    return open_jobs_view(ctx)
  end,
})

return M
