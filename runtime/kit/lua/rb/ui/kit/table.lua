-- Table: columns over rows, with a header. A selectable table moves a cursor
-- as a List does (it is one); any other scrolls.
--
--   local t = rb.ui.kit.Table.new({
--     columns = {
--       { key = "name", title = "Name", width = "fit" },
--       { key = "state", title = "State", width = 10 },
--       { key = "detail", title = "Detail", width = { grow = 1 } },
--     },
--     rows = { { name = "git", state = "on", detail = "..." } },
--     sort = { key = "name" },
--   })
--
-- A column's `width` is cells, `"N%"` of the table, `"fit"` (the widest cell,
-- default) or `{ grow = n }`, a share of what is left. `align` is "left",
-- "right" or "center". `format(value, row)` turns a value into a string or a
-- span. `style` is the column's style, or a function of the row.

local List = require("rb.ui.kit.list")
local class = require("rb.ui.kit.class")
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.Column
---@field key string
---@field title? string
---@field width? integer|string|{ grow: integer }
---@field min? integer
---@field max? integer
---@field align? "left"|"right"|"center"
---@field style? string|fun(row: table): string?
---@field format? fun(value: any, row: table): string|rb.ui.kit.Span

---@class rb.ui.kit.TableOpts
---@field columns rb.ui.kit.Column[]
---@field rows? table[]
---@field selectable? boolean
---@field sort? { key: string, desc?: boolean }
---@field gap? integer Cells between columns. Default 2.
---@field header? boolean Draw the header. Default true.
---@field empty? string
---@field styles? { header?: string, rule?: string, row?: string, selected?: string }

---@class rb.ui.kit.Table: rb.ui.kit.List
local Table = List:extend("Table")

---@param opts rb.ui.kit.TableOpts
function Table:init(opts)
  opts = opts or {}
  self._columns = opts.columns or {}
  Table.super.init(self, {
    items = {},
    key = opts.key,
    empty = opts.empty,
    styles = opts.styles,
    scrollbar = opts.scrollbar,
    multi = opts.multi,
  })
  self.opts.columns = opts.columns
  self.opts.selectable = opts.selectable
  self.opts.sort = opts.sort
  self.opts.gap = opts.gap
  self.opts.header = opts.header
  self:set_rows(opts.rows or {})
end

---Replace the rows. They are sorted when the table has a `sort`.
---@param rows table[]
function Table:set_rows(rows)
  self._source = rows or {}
  self._widths = nil
  local sorted = {}
  for i, row in ipairs(self._source) do
    sorted[i] = row
  end
  local sort = self.opts.sort
  if sort and sort.key then
    table.sort(sorted, function(a, b)
      local x, y = a[sort.key], b[sort.key]
      if x == y then
        return false
      end
      if x == nil then
        return false
      elseif y == nil then
        return true
      end
      if type(x) ~= type(y) then
        x, y = tostring(x), tostring(y)
      end
      if sort.desc then
        return x > y
      end
      return x < y
    end)
  end
  self:set_items(sorted)
end

---Sort by column `key`. The same key again flips the order.
---@param key string
---@param desc boolean?
function Table:sort_by(key, desc)
  local sort = self.opts.sort
  if desc == nil then
    desc = sort and sort.key == key and not sort.desc or false
  end
  self.opts.sort = { key = key, desc = desc }
  self:set_rows(self._source)
end

---The rows, in the order shown.
---@return table[]
function Table:rows()
  return self._items
end

function Table:_key(item)
  if self.opts.key then
    return self.opts.key(item)
  end
  return item.id or item
end

local function cell_text(column, row)
  local value = row[column.key]
  if column.format then
    value = column.format(value, row)
  end
  if type(value) == "table" then
    return tostring(value.text or ""), value.style
  end
  if value == nil then
    return "", nil
  end
  return tostring(value), nil
end

-- The width of each column at `width`.
function Table:_column_widths(width)
  if self._widths and self._widths.width == width then
    return self._widths.list
  end
  local gap = self.opts.gap or 2
  local columns = self._columns
  local avail = math.max(0, width - gap * math.max(0, #columns - 1))
  local widths, grow_total, used = {}, 0, 0
  for i, column in ipairs(columns) do
    local w = column.width or "fit"
    if type(w) == "table" then
      grow_total = grow_total + (w.grow or 1)
      widths[i] = 0
    elseif type(w) == "string" and w:match("^%d+%%$") then
      widths[i] = math.floor(avail * tonumber(w:sub(1, -2)) / 100)
    elseif w == "fit" then
      local sort = self.opts.sort
      local arrow = sort and sort.key == column.key and 2 or 0
      local fit = text.width(column.title or column.key) + arrow
      for _, row in ipairs(self._items) do
        fit = math.max(fit, text.width((cell_text(column, row))))
      end
      widths[i] = fit
    else
      widths[i] = math.tointeger(w) or 0
    end
    if column.min then
      widths[i] = math.max(widths[i], column.min)
    end
    if column.max then
      widths[i] = math.min(widths[i], column.max)
    end
    used = used + widths[i]
  end
  local rest = math.max(0, avail - used)
  if grow_total > 0 then
    local given = 0
    local last_grow
    for i, column in ipairs(columns) do
      if type(column.width) == "table" then
        local share = math.floor(rest * (column.width.grow or 1) / grow_total)
        widths[i] = math.max(column.min or 0, share)
        given = given + share
        last_grow = i
      end
    end
    widths[last_grow] = widths[last_grow] + (rest - given)
  elseif used > avail then
    -- Too wide: take cells from the widest column until it fits.
    local over = used - avail
    while over > 0 do
      local widest = 1
      for i = 2, #widths do
        if widths[i] > widths[widest] then
          widest = i
        end
      end
      if widths[widest] <= 1 then
        break
      end
      widths[widest] = widths[widest] - 1
      over = over - 1
    end
  end
  self._widths = { width = width, list = widths }
  return widths
end

function Table:_line(cells_of, width, base)
  local gap = string.rep(" ", self.opts.gap or 2)
  local widths = self:_column_widths(width)
  local line = text.line()
  for i, column in ipairs(self._columns) do
    if i > 1 then
      line:append(gap, base)
    end
    local s, style = cells_of(column)
    line:append(text.pad(s, widths[i], column.align), style or base)
  end
  return line:pad(width, base)
end

---The header line.
---@param width integer
---@return rb.ui.kit.Line
function Table:header(width)
  local style = self:style("header", "ui.table.header")
  return self:_line(function(column)
    local title = column.title or column.key
    local sort = self.opts.sort
    if sort and sort.key == column.key then
      title = title .. (sort.desc and " ↓" or " ↑")
    end
    return title, style
  end, width, style)
end

function Table:render_item(row, ctx)
  local selected = ctx.selected and self.opts.selectable
  local base = selected and self:style("selected", "ui.list.selected") or self:style("row", "ui.table.row")
  return self:_line(function(column)
    local s, style = cell_text(column, row)
    local column_style = type(column.style) == "function" and column.style(row) or column.style
    if selected then
      return s, base
    end
    return s, style or column_style
  end, ctx.width, base)
end

local SCROLL = {
  next = function(self) self.top = self.top + 1 end,
  prev = function(self) self.top = math.max(0, self.top - 1) end,
  first = function(self) self.top = 0 end,
  last = function(self) self.top = math.huge end,
  page_down = function(self) self.top = self.top + math.max(1, self._height - 1) end,
  page_up = function(self) self.top = math.max(0, self.top - math.max(1, self._height - 1)) end,
  scroll_half_down = function(self) self.top = self.top + math.max(1, self._height // 2) end,
  scroll_half_up = function(self) self.top = math.max(0, self.top - math.max(1, self._height // 2)) end,
}

function Table:actions()
  if self.opts.selectable then
    return self.ACTIONS
  end
  return SCROLL
end

function Table:_scroll_into_view(height)
  if self.opts.selectable then
    return List._scroll_into_view(self, height)
  end
  self.top = math.max(0, math.min(self.top, math.max(0, #self._rows - height)))
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function Table:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local height = math.max(1, math.tointeger(area.height) or 1)
  if self.opts.header == false then
    return List.render(self, ctx)
  end
  local rows_height = math.max(1, height - 2)
  local total = #self._rows
  local bar = self.opts.scrollbar ~= false and total > rows_height and width > 2
  local inner = bar and width - 1 or width
  local body = List.render(self, class.with_area(ctx, width, rows_height))
  return {
    kind = "vstack",
    children = {
      self:header(inner),
      text.rule(width, { style = self:style("rule", "ui.rule") }),
      body,
    },
    constraints = { "fixed:1", "fixed:1", "fixed:" .. rows_height },
  }
end

return Table
