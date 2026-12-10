-- How long a background job has run, and how it ended, as short text. The
-- status line, the job card in the transcript and `/jobs` all read it, so
-- they agree on the words.
--
-- A job has no time limit: the daemon lets it run until its command ends or
-- something stops it (`runtime/doc/ui.md`, "Jobs"). There is no timeout to
-- show, only the time it has taken.
--
-- Only seconds are known: `started_at` and `finished_at` are unix seconds.

local M = {}

-- The wall clock, in unix seconds. Specs replace it with a fixed second.
M.now = os.time

-- The style names of the live part of a job card (`ui.tool.job.*`). The
-- transcript caches the rows of a message, so the card is built with a mark
-- under `LIVE_STYLE`, after a span in `ID_STYLE` that holds the job id. Each
-- frame, `M.decorate` swaps that mark for the clock of the job it names, for
-- the rows on screen only. The mark stays where the job is not known.
M.ID_STYLE = "ui.tool.job.id"
M.LIVE_STYLE = "ui.tool.job.live"
M.MARK = "…"

---"45s", "12m03s", "3h07m". Negative and fractional input is clamped.
---@param seconds number?
---@return string
function M.format(seconds)
  seconds = math.max(0, math.floor(tonumber(seconds) or 0))
  if seconds < 60 then
    return string.format("%ds", seconds)
  elseif seconds < 3600 then
    return string.format("%dm%02ds", seconds // 60, seconds % 60)
  end
  return string.format("%dh%02dm", seconds // 3600, (seconds % 3600) // 60)
end

---Seconds a job has taken: since it started while it runs, start to end once
---it ended.
---@param job table a `JobInfo`
---@param now integer?
---@return integer
function M.elapsed(job, now)
  local started = tonumber(job.started_at)
  if not started then
    return 0
  end
  local finish = job.status == "running" and (now or M.now()) or tonumber(job.finished_at) or now or M.now()
  return math.max(0, math.floor(finish - started))
end

---How the job ended, as a short phrase and the style that suits it. A running
---job says "running".
---@param job table
---@return string phrase "running", "exit 0", "exit 2", "signal 9", "stopped"
---@return string style a `ui.tool.*` group
function M.outcome(job)
  if job.status == "running" then
    return "running", "ui.tool.glyph.pending"
  elseif job.status == "exited" then
    local code = job.exit_code
    return "exit " .. tostring(code or "?"), code == 0 and "ui.tool.glyph.ok" or "ui.tool.output.err"
  elseif job.status == "signaled" then
    return "signal " .. tostring(job.signal or "?"), "ui.tool.output.err"
  end
  return "stopped", "ui.tool.summary"
end

---The clock of a job as one phrase: "running 12m03s", "exit 0 after 3m10s".
---@param job table
---@param now integer?
---@return string text
---@return string style
function M.describe(job, now)
  local phrase, style = M.outcome(job)
  local time = M.format(M.elapsed(job, now))
  if job.status == "running" then
    return phrase .. " " .. time, style
  end
  return phrase .. " after " .. time, style
end

---The job with `id` in `state.jobs`, or nil.
---@param state table?
---@param id string
---@return table?
function M.find(state, id)
  local jobs = type(state) == "table" and state.jobs or nil
  for _, job in ipairs(type(jobs) == "table" and jobs.items or {}) do
    if job.id == id then
      return job
    end
  end
  return nil
end

---The running job that started first, or nil when none runs.
---@param state table?
---@return table?
function M.longest_running(state)
  local jobs = type(state) == "table" and state.jobs or nil
  local best
  for _, job in ipairs(type(jobs) == "table" and jobs.items or {}) do
    if job.status == "running" and (not best or (tonumber(job.started_at) or math.huge) < (tonumber(best.started_at) or math.huge)) then
      best = job
    end
  end
  return best
end

---The span a job card holds for its clock.
---@return table span
function M.placeholder()
  return { text = M.MARK, style = M.LIVE_STYLE }
end

---Fill the clock of a job card row. `row` is a line a message's cached rows
---hold, which is never changed: a row with a clock to fill comes back as a
---copy, any other row as it is.
---@param row table
---@param state table the frame's state, with `jobs`
---@return table row
---@return boolean running whether the clock it filled runs, so the frame wants another
function M.decorate(row, state)
  local spans = row.spans
  if type(spans) ~= "table" then
    return row, false
  end
  for at = 2, #spans do
    local span = spans[at]
    if span.style == M.LIVE_STYLE and spans[at - 1].style == M.ID_STYLE then
      local job = M.find(state, (tostring(spans[at - 1].text):gsub("%s+", "")))
      if not job then
        return row, false
      end
      local text, style = M.describe(job)
      local copy = {}
      for i = 1, #spans do
        copy[i] = spans[i]
      end
      copy[at] = { text = text, style = style }
      return { kind = "line", style = row.style, spans = copy }, job.status == "running"
    end
  end
  return row, false
end

return M
