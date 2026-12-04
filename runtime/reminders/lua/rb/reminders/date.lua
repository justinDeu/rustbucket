-- The date moved on. The system prompt states the date the session started
-- on and says it does not update. The first request of a session fixes that
-- date here. Any later request on another date returns the note again, and
-- the seam sends it once per transcript: it drops a note equal to the newest
-- one with its key, and says it again after a compaction summarized it away.

local M = {}

M.KEY = "date"

function M.text(date)
  return "The local date is now " .. date .. "."
end

function M.install()
  rb.on("context.inject", function(ctx)
    local date = ctx.date
    if type(date) ~= "string" or date == "" then
      return nil
    end
    local started = rb.session.state.get("start_date")
    if started == nil then
      rb.session.state.set("start_date", date)
      return nil
    end
    if date == started then
      return nil
    end
    return { { key = M.KEY, text = M.text(date) } }
  end)
end

return M
