-- The wait before a failed request goes out again, as a live block at the
-- bottom of the transcript. The daemon reports each retry
-- (`state.transcript.streaming.retry`: `attempt`, `max_retries`, `cause`,
-- `status`, `reason`, `retry_at` in Unix milliseconds) and the view clears
-- it when the request moves on, so the block only reads the state:
--
--   ! Rate limited (429) · retry 2 of 5 in 7s
--     Anthropic rate limit reached (HTTP 429): Number of request tokens…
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

-- "retry 2 of 5 in 7s", or "retry 2 of 5 now" once the wait is over.
function M.progress(retry, now)
  local text = string.format("retry %d of %d", retry.attempt or 0, retry.max_retries or 0)
  local left = M.seconds_left(retry, now)
  if left > 0 then
    return text .. " in " .. wait_text(left)
  end
  return text .. " now"
end

-- The block's node for `retry` at `width`, or nil.
function M.node(retry, width, now)
  if type(retry) ~= "table" then return nil end
  local room = math.max(8, (tonumber(width) or 80) - 4)
  local children = {
    {
      kind = "line",
      spans = {
        { text = "! ", style = "ui.transcript.retry" },
        { text = M.headline(retry), style = "ui.transcript.retry" },
        { text = " \194\183 " .. M.progress(retry, now), style = "body.dim" },
      },
    },
  }
  local reason = tostring(retry.reason or ""):gsub("%s+", " ")
  if reason ~= "" then
    children[#children + 1] = {
      kind = "line",
      spans = {
        { text = "  ", style = "body.dim" },
        { text = rb.ui.text.ellipsize(reason, room - 2), style = "body.dim" },
      },
    }
  end
  return { kind = "vstack", children = children }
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
