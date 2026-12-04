-- Live shell output, background jobs: the tail under a running tool call,
-- the card for a job or a background agent that ended, the status line count
-- and /jobs.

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

local function elapsed_text(seconds)
  seconds = tonumber(seconds) or 0
  if seconds < 60 then
    return string.format("%ds", seconds)
  elseif seconds < 3600 then
    return string.format("%dm%02ds", seconds // 60, seconds % 60)
  end
  return string.format("%dh%02dm", seconds // 3600, (seconds % 3600) // 60)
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
          { text = " " .. phrase .. " after " .. elapsed_text(block.elapsed_seconds), style = "body.dim" },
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
          { text = " " .. phrase .. " after " .. elapsed_text(block.elapsed_seconds), style = "body.dim" },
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

-- Running background jobs, next to the status. Nothing when none run.
rb.ui.statusline.segment("jobs", {
  render = function(state)
    local jobs = state.jobs
    local running = jobs and tonumber(jobs.running_count) or 0
    if running == 0 then
      return nil
    end
    return { text = "jobs:" .. tostring(running), style = "status.warn" }
  end,
})

local function size_text(bytes)
  bytes = tonumber(bytes) or 0
  if bytes == 0 then
    return "none yet"
  elseif bytes < 1024 then
    return string.format("%d B", bytes)
  elseif bytes < 1048576 then
    return string.format("%.1f KiB", bytes / 1024)
  end
  return string.format("%.1f MiB", bytes / 1048576)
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

-- Collapse whitespace so a multi-line command takes one row.
local function one_line(text)
  return (tostring(text or ""):gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
end

local function jobs_of(state)
  local jobs = type(state) == "table" and state.jobs or nil
  return type(jobs) == "table" and jobs or {}
end

-- The rows of the table: one per job, running first.
local function job_rows(state)
  local now = os.time()
  local rows = {}
  for _, job in ipairs(display_order(jobs_of(state).items)) do
    local glyph, label, tone = job_look(job)
    local elapsed = (job.finished_at or now) - (job.started_at or now)
    rows[#rows + 1] = {
      id = job.id,
      glyph = glyph,
      name = tostring(job.id),
      state = label,
      time = elapsed_text(math.max(0, elapsed)),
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
  return wctx.ipc.request("KillJob", { session_id = wctx.session_id, job_id = row.job.id })
end

local function copy_path(row)
  if not row then
    return nil
  end
  local path = tostring(row.job.log_path or "")
  if rb.ui.clipboard.copy(path) then
    rb.ui.notify({ text = "copied " .. path })
  else
    rb.ui.notify({ text = "copy failed", level = "warn" })
  end
end

local M = {}

-- The window that is open, so a second /jobs brings it forward.
local open_view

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

---The details of a job, as key and value lines `width` wide.
---@param job table
---@param width integer
---@return rb.ui.kit.Line[]
function M.detail(job, width)
  return rb.ui.kit.text.kv_lines({
    { "command", one_line(job.command) },
    { "log", tostring(job.log_path or "") },
    { "output", size_text(job.log_bytes) },
  }, { width = width, key_width = 8 })
end

---Open the view over `state.jobs`. It renders when a job event arrives, on
---a key, and once a second for the running times.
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
      ["<CR>"] = false,
      x = { selected(stop), desc = "stop" },
      d = selected(stop),
      ["<Del>"] = selected(stop),
      y = { selected(copy_path), desc = "copy log path" },
    },
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 80
      local rows = job_rows(ctx.state)
      tbl:set_rows(rows)
      local boxes = { M.summary(rows), { child = tbl, size = { grow = 1 } } }
      local row = tbl:selected()
      if row then
        boxes[#boxes + 1] = kit.text.rule(nil, { text = tostring(row.job.id) })
        boxes[#boxes + 1] = kit.text.stack(M.detail(row.job, width))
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
        session_id = ctx.session_id,
        job_id     = id,
      })
    end
    return open_jobs_view(ctx)
  end,
})

return M
