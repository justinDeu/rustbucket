-- The wait before a failed request goes out again, as a live block at the
-- bottom of the transcript. The daemon reports each retry
-- (`state.transcript.streaming.retry`: `attempt`, `max_retries`, `cause`,
-- `status`, `reason`, `retry_at` in Unix milliseconds) and the view clears
-- it when the request moves on, so the block only reads the state:
--
--   ╭─────────────────────────────────────────────────────────────────╮
--   │  ! Rate limited (429) · Retry attempt 2/5 · Trying again in 7s  │
--   │    Anthropic rate limit reached (HTTP 429)                      │
--   ╰─────────────────────────────────────────────────────────────────╯
--
-- A warning box (`rb.ui.live.box`) with a blank row above it.
--
-- Nothing stays in the transcript once the request gets through. Retries
-- that run out end in the error, shown as any error is.

local M = {}

-- The key of the block in `rb.ui.live`.
M.KEY = "rb.retry"

-- The wall clock the countdown reads, in Unix seconds. Tests replace it.
M.now = os.time

local CAUSES = {
  rate_limited = "Rate limited",
  overloaded = "Overloaded",
  server = "Server error",
  connection = "Connection failed",
}

-- "Rate limited (429)", "Connection failed".
function M.headline(retry)
  local words = CAUSES[retry.cause] or "Request failed"
  if retry.status then
    words = words .. " (" .. tostring(retry.status) .. ")"
  end
  return words
end

-- Whole seconds until `retry_at`, rounded up, never below 0.
function M.seconds_left(retry, now)
  local left = (tonumber(retry.retry_at) or 0) / 1000 - (now or M.now())
  return math.max(0, math.ceil(left))
end

local function wait_text(seconds)
  if seconds >= 60 then
    return string.format("%dm%02ds", seconds // 60, seconds % 60)
  end
  return string.format("%ds", seconds)
end

local function attempt_text(retry)
  return string.format("Retry attempt %d/%d", retry.attempt or 0, retry.max_retries or 0)
end

local function countdown(retry, now)
  local left = M.seconds_left(retry, now)
  return left > 0 and ("Trying again in " .. wait_text(left)) or "Trying again now"
end

local SEP = " · "

function M.progress(retry, now)
  return attempt_text(retry) .. SEP .. countdown(retry, now)
end

-- Keep the attempt number and the countdown intact as the screen narrows.
function M.node(retry, width, now)
  if type(retry) ~= "table" then return nil end
  local inner = rb.ui.live.inner(width)
  local headline = "! " .. M.headline(retry)
  local attempt = attempt_text(retry)
  local when = countdown(retry, now)
  local lines = {}
  local used = 0
  local function part(text, style, keep_end)
    local room = rb.ui.text.width(text)
    if used > 0 and used + rb.ui.text.width(SEP) + room <= inner then
      local row = lines[#lines]
      row[#row + 1] = { text = SEP, style = "ui.live.warn.dim" }
      used = used + rb.ui.text.width(SEP)
    else
      lines[#lines + 1] = {}
      used = 0
    end
    local row = lines[#lines]
    row[#row + 1] = { text = rb.ui.text.ellipsize(text, inner, keep_end), style = style }
    used = used + room
  end
  part(headline, "ui.live.warn.text")
  part(attempt, "ui.live.warn.dim", true)
  part(when, "ui.live.warn.countdown", true)
  local reason = tostring(retry.reason or ""):gsub("%s+", " ")
  if reason ~= "" and inner > 2 then
    lines[#lines + 1] = {
      { text = "  " .. rb.ui.text.ellipsize(reason, inner - 2), style = "ui.live.warn.dim" },
    }
  end
  return rb.ui.live.box({ level = "warn", lines = lines, width = width })
end

function M.render(ctx)
  local state = ctx and ctx.state
  local retry = state and state.transcript and state.transcript.streaming
    and state.transcript.streaming.retry
  if type(retry) ~= "table" then return nil end
  -- The countdown ticks once a second, whether or not a spinner wakes the
  -- loop meanwhile.
  if rb.ui.request_redraw_after then rb.ui.request_redraw_after(1000) end
  return M.node(retry, ctx.width)
end

rb.ui.live.set(M.KEY, { order = 10, render = function(ctx) return M.render(ctx) end },
  { redraw = false })

return M
