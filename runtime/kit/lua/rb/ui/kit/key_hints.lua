-- KeyHints: `key desc` pairs, in a row (a footer, a status line) or in a
-- column (the clue box). It takes a kit keys table (the `desc` of each entry)
-- or the `next` rows of a `keys.pending` event.
--
--   rb.ui.kit.KeyHints.new({ keys = { q = { "close", desc = "close" } } })
--   rb.ui.kit.KeyHints.new({ rows = ctx.next, layout = "column" })
--
-- `rb.ui.kit.clue` shows the column in a small window at the bottom right
-- while a chord waits, as mini.clue does.

local Component = require("rb.ui.kit.class").Component
local keys_mod = require("rb.ui.kit.keys")
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.HintRow
---@field key string
---@field desc? string
---@field action? string
---@field more? integer Longer bindings the key starts.

---@class rb.ui.kit.KeyHintsOpts
---@field keys? table<string, any> A kit keys table: entries with a `desc` show.
---@field rows? rb.ui.kit.HintRow[] Rows as `keys.pending` lists them, instead of `keys`.
---@field layout? "row"|"column" Default "row".
---@field max_rows? integer The most rows a column shows; the rest are counted. Default 12.
---@field styles? { key?: string, desc?: string, group?: string, more?: string }

---@class rb.ui.kit.KeyHints: rb.ui.kit.Component
local KeyHints = Component:extend("KeyHints")

---@param opts rb.ui.kit.KeyHintsOpts?
function KeyHints:init(opts)
  KeyHints.super.init(self, opts)
  self._node = nil
end

---Replace the rows (`keys.pending` shape).
---@param rows rb.ui.kit.HintRow[]
function KeyHints:set_rows(rows)
  self.opts.rows = rows
  self.opts.keys = nil
  self._node = nil
  self:redraw()
end

---Replace the keys (kit keys table).
---@param keys table<string, any>
function KeyHints:set_keys(keys)
  self.opts.keys = keys
  self.opts.rows = nil
  self._node = nil
  self:redraw()
end

---What a row says: its `desc`, else its action, and `+N keys` for a key
---that starts longer chords.
---@param row rb.ui.kit.HintRow
---@return string
function KeyHints.describe(row)
  local what = row.desc or row.action or ""
  if row.more and row.more > 0 then
    local more = string.format("+%d key%s", row.more, row.more == 1 and "" or "s")
    what = what ~= "" and (what .. " (" .. more .. ")") or more
  end
  return what
end

---The rows to show, `{ key, what, group }`: for `keys` the footer's groups,
---for `rows` the rows as given.
---@return { key: string, what: string, group: boolean }[]
function KeyHints:entries()
  local out = {}
  if self.opts.rows then
    for _, row in ipairs(self.opts.rows) do
      out[#out + 1] = { key = row.key, what = KeyHints.describe(row), group = (row.more or 0) > 0 }
    end
    return out
  end
  for _, group in ipairs(keys_mod.groups(self.opts.keys or {})) do
    out[#out + 1] = { key = group.key, what = group.desc, group = false }
  end
  return out
end

---The widest row of a column, in cells.
---@return integer
function KeyHints:preferred_width()
  local key_width, widest = 0, 0
  local entries = self:entries()
  for _, e in ipairs(entries) do
    key_width = math.max(key_width, text.width(e.key))
  end
  for i, e in ipairs(entries) do
    if i > (self.opts.max_rows or 12) then
      break
    end
    widest = math.max(widest, key_width + 2 + text.width(e.what))
  end
  return widest
end

function KeyHints:_row_node(width)
  local line = text.line()
  for i, e in ipairs(self:entries()) do
    if i > 1 then
      line:append("  ")
    end
    line:append(e.key, self:style("key", "ui.key"))
    line:append(" " .. e.what, self:style("desc", "ui.key.desc"))
  end
  return line:truncate(width)
end

function KeyHints:_column_node(width)
  local entries = self:entries()
  local max_rows = self.opts.max_rows or 12
  local key_width = 0
  for _, e in ipairs(entries) do
    key_width = math.max(key_width, text.width(e.key))
  end
  local lines = {}
  for i = 1, math.min(#entries, max_rows) do
    local e = entries[i]
    local line = text.line()
    line:append(text.pad(e.key, key_width + 2), self:style("key", "ui.key"))
    line:append(e.what, e.group and self:style("group", "ui.accent") or self:style("desc", "ui.key.desc"))
    lines[#lines + 1] = line:truncate(width)
  end
  if #entries > max_rows then
    lines[#lines + 1] = text.line({ { text = string.format("… %d more", #entries - max_rows), style = self:style("more", "ui.muted") } })
  end
  return text.stack(lines)
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function KeyHints:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  if self._node and self._width == width then
    return self._node
  end
  if self.opts.layout == "column" then
    self._node = self:_column_node(width)
  else
    self._node = self:_row_node(width)
  end
  self._width = width
  return self._node
end

return KeyHints
