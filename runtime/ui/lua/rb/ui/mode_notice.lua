-- The notice that a mode the session wants cannot run for want of a
-- reviewer model: a card framed and colored as the approval card is, where
-- the session starts (under the last message, above the reply to come), that
-- says which mode runs instead and the two ways to set the reviewer. In a
-- session with no message yet it sits above the welcome screen.
--
--   ╭─ ! Auto mode is off ──────────────────────────── running in Regular ─╮
--   │ No reviewer model is set: tool calls ask you first.                  │
--   │                                                                      │
--   │ /settings  Auto review › Model                         │
--   │ init.lua   rb.opt.permissions = { modes = { auto = {                 │
--   │              reviewer = { provider = "…", model = "…" },             │
--   │            } } }                                                     │
--   ╰─────────────────────── Default mode Regular in /settings stops this ─╯
--
-- The transcript lays its content out as rows, so the frame is drawn here,
-- row by row. The daemon's `ModeUnavailable` sets
-- `state.permission.unavailable`; the view clears it when the mode changes
-- or the user sends a line. Nothing here sends a request.

local M = {}

-- The key of the block in `rb.ui.live`.
M.KEY = "rb.mode_notice"

-- The widest the card grows: past it, a line is harder to read.
M.max_width = 84

-- The width of the column the ways' names take.
local KEY_WIDTH = 11

local function capitalize(word)
  word = tostring(word or "")
  return (word:gsub("^%l", string.upper))
end

-- The Lua line that names the reviewer of `mode`.
function M.lua_line(mode)
  return string.format(
    'rb.opt.permissions = { modes = { %s = { reviewer = { provider = "…", model = "…" } } } }',
    tostring(mode)
  )
end

-- The same Lua broken where it reads, for a card too narrow for one line,
-- and more for one narrower still.
function M.lua_lines(mode, room)
  local head = string.format("rb.opt.permissions = { modes = { %s = {", tostring(mode))
  local reviewer = '  reviewer = { provider = "…", model = "…" },'
  if rb.ui.text.width(reviewer) <= room then
    return { head, reviewer, "} } }" }
  end
  return { head, "  reviewer = {", '    provider = "…",', '    model = "…",', "  },", "} } }" }
end

-- The words of the card for `notice` (`mode`, `label`, `fallback`, `missing`).
function M.words(notice)
  local label = tostring(notice.label ~= "" and notice.label or capitalize(notice.mode))
  local missing = {}
  for _, part in ipairs(notice.missing or {}) do
    missing[part] = true
  end
  local unset = missing.model and "No reviewer model is set"
    or "The reviewer model has no provider set"
  local words = {}
  if notice.fallback then
    words.title = label .. " mode is off"
    words.right = "running in " .. capitalize(notice.fallback)
    words.explain = unset .. ": tool calls ask you first."
    words.footer = "Default mode " .. capitalize(notice.fallback) .. " in /settings stops this"
  else
    words.title = label .. " mode needs a reviewer"
    words.right = "mode unchanged"
    words.explain = unset .. ", so " .. label:lower() .. " mode cannot run."
  end
  return words
end

local function span(text, style)
  return { text = text, style = style }
end

local function line(spans)
  return { kind = "line", spans = spans }
end

-- `─` repeated `n` times.
local function rule(n)
  return string.rep("─", math.max(0, n))
end

-- The top border: the title at the left, the right label at the right.
local function top(width, title, right)
  local cells = rb.ui.text.width
  local room = width - 2
  title = " " .. title .. " "
  right = right and (" " .. right .. " ") or ""
  if cells(title) + cells(right) + 2 > room then
    right = ""
  end
  if cells(title) + 2 > room then
    title = " " .. rb.ui.text.ellipsize(title:sub(2), room - 3) .. " "
  end
  local fill = room - 2 - cells(title) - cells(right)
  local spans = {
    span("╭─", "ui.mode_notice.border"),
    span(title, "ui.mode_notice.title"),
    span(rule(fill), "ui.mode_notice.border"),
  }
  if right ~= "" then
    spans[#spans + 1] = span(right, "ui.mode_notice.right")
  end
  spans[#spans + 1] = span("─╮", "ui.mode_notice.border")
  return line(spans)
end

-- The bottom border, with `footer` at its right when it fits.
local function bottom(width, footer)
  local cells = rb.ui.text.width
  local room = width - 2
  local label = footer and (" " .. footer .. " ") or ""
  if cells(label) + 2 > room then
    label = ""
  end
  local spans = {
    span("╰" .. rule(room - 1 - cells(label)), "ui.mode_notice.border"),
  }
  if label ~= "" then
    spans[#spans + 1] = span(label, "ui.mode_notice.footer")
  end
  spans[#spans + 1] = span("─╯", "ui.mode_notice.border")
  return line(spans)
end

-- A row inside the frame: `spans` padded to the frame's inner width.
local function framed(spans, inner)
  local used = 0
  for _, s in ipairs(spans) do
    used = used + rb.ui.text.width(s.text)
  end
  local row = { span("│ ", "ui.mode_notice.border") }
  for _, s in ipairs(spans) do
    row[#row + 1] = s
  end
  row[#row + 1] = span(string.rep(" ", math.max(0, inner - used)) .. " │", "ui.mode_notice.border")
  return line(row)
end

-- The card for `notice` at `width`, or nil.
function M.node(notice, width)
  if type(notice) ~= "table" or not notice.mode then
    return nil
  end
  local words = M.words(notice)
  -- The transcript's gutter takes a cell of the width it hands out.
  local card_width = math.min((tonumber(width) or 80) - 1, M.max_width)
  if card_width < 24 then
    return nil
  end
  local inner = card_width - 4
  local rows = { top(card_width, "! " .. words.title, words.right) }
  local wrapped = rb.ui.text.wrap({ span(words.explain, "ui.mode_notice.text") }, inner)
  for _, spans in ipairs(wrapped) do
    rows[#rows + 1] = framed(spans, inner)
  end
  rows[#rows + 1] = framed({}, inner)
  -- The two ways, as the approval card shows its keys: the way in a column,
  -- what to do after it, a long value wrapped under itself.
  local value_room = math.max(8, inner - KEY_WIDTH)
  local function way(key, spans)
    for at, value in ipairs(rb.ui.text.wrap(spans, value_room)) do
      local lead = at == 1 and key or ""
      local row = { span(lead .. string.rep(" ", KEY_WIDTH - rb.ui.text.width(lead)), "ui.mode_notice.key") }
      for _, s in ipairs(value) do
        row[#row + 1] = s
      end
      rows[#rows + 1] = framed(row, inner)
    end
  end
  way("/settings", { span("Auto review › Model", "ui.mode_notice.text") })
  if rb.ui.text.width(M.lua_line(notice.mode)) <= value_room then
    way("init.lua", { span(M.lua_line(notice.mode), "ui.mode_notice.code") })
  else
    for at, text in ipairs(M.lua_lines(notice.mode, value_room)) do
      way(at == 1 and "init.lua" or "", { span(text, "ui.mode_notice.code") })
    end
  end
  rows[#rows + 1] = bottom(card_width, words.footer)
  return { kind = "vstack", wrapped = true, children = rows }
end

function M.render(ctx)
  local state = ctx and ctx.state
  local notice = state and state.permission and state.permission.unavailable
  if type(notice) ~= "table" then
    return nil
  end
  return M.node(notice, ctx.width)
end

rb.ui.live.set(M.KEY, { order = 5, place = "lead", render = function(ctx) return M.render(ctx) end },
  { redraw = false })

return M
