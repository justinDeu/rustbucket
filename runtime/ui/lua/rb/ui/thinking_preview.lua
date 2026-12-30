-- One readable activity line. The source stays intact for expansion and search.
local M = {}
local HOLD = 3000

-- Look for complete sentences or Markdown headings near the live edge.
-- Skip the first partial sentence when sampling a large block.
function M.excerpt(text, live)
  local cut = #text > 2400
  local sample = cut and text:sub(-2400) or text
  if cut then sample = sample:gsub("^[^%s]*", "", 1) end
  local candidate, fallback
  for raw in sample:gmatch("[^\r\n]+") do
    local heading = raw:match("^%s*#+%s+(.+)") or raw:match("^%s*%*%*(.-)%*%*%s*$")
    local line = (heading or raw):gsub("%*%*", ""):gsub("%s+", " "):match("^%s*(.-)%s*$")
    if line and line ~= "" then
      if not cut then fallback = line end
      if heading and not cut then candidate = line end
      local start = 1
      local padded = line .. " "
      while true do
        local stop, after = padded:find("[.!?]%s+", start)
        if not stop then break end
        local sentence = line:sub(start, stop)
        if not cut and #sentence >= 14 and sentence:find("%s") then candidate = sentence end
        cut, start = false, after + 1
      end
      cut = false
    end
  end
  if candidate then return candidate end
  if not fallback then
    local stop = utf8.offset(text, 256) or #text + 1
    fallback = text:sub(1, stop - 1):match("^[^\r\n]+") or ""
  end
  if live then
    if #fallback < 28 then return "" end
    fallback = (fallback:match("^(.*)%s+%S*$") or fallback) .. "…"
  end
  return fallback
end

function M.clip(text, room)
  local width = math.max(1, room - math.min(3, math.floor(room / 4)))
  if rb.ui.text.width(text) <= width then return text end
  local line = rb.ui.text.ellipsize(text, width)
  local words = line:match("^(.*)%s+%S*…$")
  if words and rb.ui.text.width(words) >= width // 2 then return words .. "…" end
  return line
end

function M.frame(s, text, room)
  local now = rb.ui.monotonic_ms()
  if not s.head or #text < s.size or text:sub(1, #s.head) ~= s.head then
    s.head, s.visible, s.due = text:sub(1, 64), "", 0
    s.shown_size, s.shown_summary = nil, nil
  end
  s.size = #text
  if s.summary ~= s.shown_summary or (not s.summary and s.size ~= s.shown_size) then
    if now >= s.due then
      local next_line = s.summary or M.excerpt(text, true)
      s.shown_summary, s.shown_size = s.summary, s.size
      if next_line ~= "" and next_line ~= s.visible then
        s.visible, s.due = next_line, now + HOLD
      end
    else
      rb.ui.request_redraw_after(s.due - now)
    end
  end
  return M.clip(s.visible, room)
end

-- Carry exactly the visible excerpt across the first prose/tool delta and
-- commit. Keep only a bounded set of screenfuls, never the reasoning itself.
local live, settled, order = {}, {}, {}
local session
function M.bind(ctx, block, index, active)
  local vm = ctx.vm or {}
  local id = ctx.state and ctx.state.session_id
  if session ~= id then
    live, settled, order, session = {}, {}, {}, id
  end
  local key = tostring(vm.index) .. ":" .. index
  local s = live[key]
  if active then
    if not s then
      s = {}
      live[key] = s
    end
    s.summary = ctx.summary
    ctx.preview = s
    return
  end
  local text = block.text or block.thinking or ""
  local saved = vm.message_id and (vm.message_id .. ":" .. index)
  if saved and settled[saved] then
    ctx.excerpt = settled[saved]
  elseif s and s.head and s.visible ~= "" and #text >= s.size and text:sub(1, #s.head) == s.head then
    ctx.excerpt = s.visible
    if saved then
      settled[saved], live[key] = s.visible, nil
      order[#order + 1] = saved
      if #order > 64 then settled[table.remove(order, 1)] = nil end
    end
  end
end

function M.idle()
  live = {}
end

return M
