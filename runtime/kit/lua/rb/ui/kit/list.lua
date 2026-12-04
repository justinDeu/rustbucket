-- List: a selectable list that builds nodes for the rows on screen only.
-- The selection is kept by key: replacing the items keeps the cursor on the
-- same item when it is still there.
--
--   local list = rb.ui.kit.List.new({
--     items = { { id = "a", text = "alpha", detail = "first" }, { id = "b", text = "beta" } },
--   })
--   list:on("submit", function(_, item) print(item.id) end)
--
-- An item is `{ id?, text, detail?, hint?, icon?, section?, disabled?, value? }`,
-- or `{ separator = true, text? }` for a rule between items. Items that share
-- a `section` are headed by it. `render_item(item, ctx)` draws an item your
-- way: `ctx` has `width`, `selected`, `marked` and `focused`, and it returns a
-- node one row high.

local Component = require("rb.ui.kit.class").Component
local text = require("rb.ui.kit.text")
local Scroll = require("rb.ui.kit.scroll")

---@class rb.ui.kit.ListItem
---@field id? string|integer
---@field text? string
---@field detail? string Dim text after the label.
---@field hint? string Dim text at the right edge, such as a key.
---@field icon? string
---@field section? string
---@field disabled? boolean
---@field separator? boolean
---@field value? any

---@class rb.ui.kit.ListOpts
---@field items? rb.ui.kit.ListItem[]
---@field key? fun(item: rb.ui.kit.ListItem): any The key that keeps the selection. Default `id`, then `text`.
---@field render_item? fun(item: rb.ui.kit.ListItem, ctx: table): table
---@field multi? boolean `toggle_mark` marks items; `submit` hands over the marked ones.
---@field wrap_cursor? boolean Moving past the end goes to the other end.
---@field empty? string What shows when there are no items.
---@field selected? any The key, or the index, of the item the cursor starts on.
---@field scrolloff? integer Rows kept in view around the cursor. Default 1.
---@field scrollbar? boolean Default true.
---@field styles? { item?: string, selected?: string, section?: string, disabled?: string, detail?: string, marker?: string, empty?: string }

---@class rb.ui.kit.List: rb.ui.kit.Component
---@field cursor integer The index of the selected item, 0 when there is none.
local List = Component:extend("List")

-- The hotkeys of `items` as one comparable string, so `set_items` can tell a
-- change cheaply and emit `keys_changed` only then: the panel that holds the
-- list binds the new keys, and nothing runs per frame.
local function hotkey_set(items)
  local keys = {}
  for _, item in ipairs(items or {}) do
    if type(item) == "table" and item.key and not item.separator then
      keys[#keys + 1] = item.key
    end
  end
  table.sort(keys)
  return table.concat(keys, "\x1f")
end

---@param opts rb.ui.kit.ListOpts?
function List:init(opts)
  List.super.init(self, opts)
  self.top = 0
  self.cursor = 0
  self._height = 1
  self._marked = {}
  self:set_items(self.opts.items or {}, self.opts.selected)
end

function List:_key(item)
  if self.opts.key then
    return self.opts.key(item)
  end
  if item.id ~= nil then
    return item.id
  end
  return item.text
end

local function selectable(item)
  return item and not item.separator and not item.disabled
end

-- The rows: a heading where the section changes, then the item.
function List:_build()
  local rows = {}
  local section
  self._row_of = {}
  for index, item in ipairs(self._items) do
    if item.section and item.section ~= section and not item.separator then
      section = item.section
      rows[#rows + 1] = { heading = section }
    end
    rows[#rows + 1] = { index = index }
    self._row_of[index] = #rows
  end
  self._rows = rows
end

---Replace the items. The cursor stays on the item with the same key, else
---on the same place. When the items' hotkeys differ, the list emits
---`keys_changed`: the panel that holds it binds the new keys.
---@param items rb.ui.kit.ListItem[]
---@param selected any? The key or index to select instead.
function List:set_items(items, selected)
  local old_hotkeys = hotkey_set(self._items)
  local old = self:selected()
  local old_key = old and self:_key(old)
  local old_cursor = self.cursor
  self._items = items or {}
  self:_build()
  local marked = {}
  for _, item in ipairs(self._items) do
    local key = self:_key(item)
    if key ~= nil and self._marked[key] then
      marked[key] = true
    end
  end
  self._marked = marked
  self.cursor = 0
  if selected ~= nil then
    self:select(selected, true)
  elseif old_key ~= nil then
    self:select(old_key, true)
  end
  if self.cursor == 0 then
    self:_move_to(math.max(1, math.min(old_cursor, #self._items)), 1, true)
  end
  self:redraw()
  if hotkey_set(self._items) ~= old_hotkeys then
    self:emit("keys_changed")
  end
end

---The items.
---@return rb.ui.kit.ListItem[]
function List:items()
  return self._items
end

---The selected item and its index, or nil.
---@return rb.ui.kit.ListItem?, integer?
function List:selected()
  local item = self._items and self._items[self.cursor]
  if item then
    return item, self.cursor
  end
  return nil
end

-- Put the cursor on the first selectable item from `index` in `step`
-- direction, then the other way.
function List:_move_to(index, step, quiet)
  local n = #self._items
  if n == 0 then
    self.cursor = 0
    return false
  end
  index = math.max(1, math.min(index, n))
  local found
  for i = index, step > 0 and n or 1, step do
    if selectable(self._items[i]) then
      found = i
      break
    end
  end
  if not found then
    for i = index, step > 0 and 1 or n, -step do
      if selectable(self._items[i]) then
        found = i
        break
      end
    end
  end
  if not found then
    self.cursor = 0
    return false
  end
  local moved = found ~= self.cursor
  self.cursor = found
  if moved and not quiet then
    self:emit("change", self._items[found], found)
  end
  return moved
end

---Select the item with key `key`, or at index `key` when no item has it.
---@param key any
---@param quiet boolean? Do not emit `change`.
---@return boolean found
function List:select(key, quiet)
  for index, item in ipairs(self._items) do
    if selectable(item) and self:_key(item) == key then
      self:_move_to(index, 1, quiet)
      return true
    end
  end
  if math.type(key) == "integer" and self._items[key] then
    self:_move_to(key, 1, quiet)
    return true
  end
  return false
end

---Move the cursor by `delta` selectable items.
---@param delta integer
function List:move(delta)
  local n = #self._items
  if n == 0 then
    return
  end
  local step = delta > 0 and 1 or -1
  local index = self.cursor
  local count = math.abs(delta)
  while count > 0 do
    local next_index = index + step
    while self._items[next_index] and not selectable(self._items[next_index]) do
      next_index = next_index + step
    end
    if not self._items[next_index] then
      if self.opts.wrap_cursor and math.abs(delta) == 1 then
        next_index = step > 0 and 1 or n
        self:_move_to(next_index, step)
        return
      end
      break
    end
    index = next_index
    count = count - 1
  end
  if index ~= self.cursor and index > 0 then
    self:_move_to(index, step)
  end
end

---The marked items, in list order (multi lists).
---@return rb.ui.kit.ListItem[]
function List:marked()
  local out = {}
  for _, item in ipairs(self._items) do
    local key = self:_key(item)
    if key ~= nil and self._marked[key] then
      out[#out + 1] = item
    end
  end
  return out
end

---Mark or unmark the selected item.
function List:toggle_mark()
  local item = self:selected()
  if not item then
    return
  end
  local key = self:_key(item)
  self._marked[key] = not self._marked[key] or nil
  self:emit("mark", item, self._marked[key] == true)
end

---Hand over the selected item, or the marked ones in a multi list: emits
---`submit` with them and `ctx`. Returns the command result a handler
---returned.
---@param ctx table?
---@return table? result
function List:submit(ctx)
  if self.opts.multi then
    local marked = self:marked()
    if #marked == 0 and self:selected() then
      marked = { (self:selected()) }
    end
    return self:emit("submit", marked, ctx)
  end
  local item = self:selected()
  if item then
    return self:emit("submit", item, ctx)
  end
  return nil
end

local function page(self)
  return math.max(1, self._height - 1)
end

List.ACTIONS = {
  next = function(self) self:move(1) end,
  prev = function(self) self:move(-1) end,
  first = function(self) self:_move_to(1, 1) end,
  last = function(self) self:_move_to(#self._items, -1) end,
  page_down = function(self) self:move(page(self)) end,
  page_up = function(self) self:move(-page(self)) end,
  scroll_half_down = function(self) self:move(math.max(1, self._height // 2)) end,
  scroll_half_up = function(self) self:move(-math.max(1, self._height // 2)) end,
  submit = function(self, ctx) return self:submit(ctx) or true end,
  toggle_mark = function(self)
    if not self.opts.multi then
      return false
    end
    self:toggle_mark()
    self:move(1)
  end,
}

---The default look of an item: an accent bar on the selected row, the
---label, the detail after it and the hint at the right edge.
---@param item rb.ui.kit.ListItem
---@param ctx { width: integer, selected: boolean, marked: boolean, focused: boolean, multi: boolean }
---@return rb.ui.kit.Line
function List:render_item(item, ctx)
  if self.opts.render_item then
    return self.opts.render_item(item, ctx)
  end
  if item.separator then
    return text.rule(ctx.width, { text = item.text, style = "ui.rule" })
  end
  local base = item.disabled and self:style("disabled", "ui.list.disabled")
    or (ctx.selected and self:style("selected", "ui.list.selected") or self:style("item", "ui.list.item"))
  local line = text.line()
  line:append(ctx.selected and "▌" or " ", ctx.selected and self:style("marker", "ui.list.marker") or base)
  line:append(" ", base)
  if ctx.multi then
    line:append(ctx.marked and "● " or "○ ", ctx.marked and "ui.list.marker" or "ui.muted")
  end
  if item.icon then
    line:append(item.icon .. " ", base)
  end
  line:append(item.text or "", base)
  local detail_style = ctx.selected and "ui.list.selected.detail" or self:style("detail", "ui.list.detail")
  if item.detail and item.detail ~= "" then
    line:append("  " .. item.detail, detail_style)
  end
  local hint = item.hint and item.hint ~= "" and (" " .. item.hint .. " ") or nil
  local room = ctx.width - (hint and text.width(hint) or 0)
  line = line:truncate(room):pad(room, base)
  if hint then
    line:append(hint, detail_style)
  end
  return line
end

-- Keep the cursor's row in view with `scrolloff` rows around it.
function List:_scroll_into_view(height)
  local total = #self._rows
  local row = self._row_of[self.cursor] or 1
  -- A heading right above the first item comes into view with it.
  local off = math.min(self.opts.scrolloff or 1, (height - 1) // 2)
  if row - 1 - off < self.top then
    self.top = math.max(0, row - 1 - off)
    if self._rows[row - 1] and self._rows[row - 1].heading and self.top == row - 1 then
      self.top = row - 2
    end
  elseif row + off > self.top + height then
    self.top = row + off - height
  end
  self.top = math.max(0, math.min(self.top, math.max(0, total - height)))
end

---@param ctx { area: { width: integer, height: integer }, focused?: boolean }
---@return table
function List:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local height = math.max(1, math.tointeger(area.height) or 1)
  self._height = height
  if #self._items == 0 then
    return { kind = "text", text = self.opts.empty or "nothing here", style = self:style("empty", "ui.muted") }
  end
  local total = #self._rows
  local bar = self.opts.scrollbar ~= false and total > height and width > 2
  local inner = bar and width - 1 or width
  self:_scroll_into_view(height)
  local children, constraints = {}, {}
  for r = self.top + 1, math.min(total, self.top + height) do
    local row = self._rows[r]
    if row.heading then
      local heading = text.line()
      heading:append("  " .. row.heading, self:style("section", "ui.list.section"))
      children[#children + 1] = heading:truncate(inner)
    else
      local item = self._items[row.index]
      local key = self:_key(item)
      children[#children + 1] = self:render_item(item, {
        width = inner,
        selected = row.index == self.cursor,
        marked = key ~= nil and self._marked[key] == true,
        focused = self.focused or ctx.focused == true,
        multi = self.opts.multi == true,
      })
    end
    constraints[#constraints + 1] = "fixed:1"
  end
  local content = { kind = "vstack", children = children, constraints = constraints }
  if not bar then
    return content
  end
  return {
    kind = "hstack",
    children = { content, Scroll.bar(self.top, height, total) },
    constraints = { "grow:1", "fixed:1" },
  }
end

return List
