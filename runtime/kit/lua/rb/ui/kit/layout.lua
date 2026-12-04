-- Layout: boxes in a column or a row, one host window for all of them.
-- Each box holds one component, one node or another layout. Focus moves
-- between the boxes that take actions with `focus_next` and `focus_prev`.
--
--   local kit = rb.ui.kit
--   local layout = kit.layout.row({
--     { name = "list", size = "40%", border = "rounded", title = "Jobs", child = list },
--     { name = "detail", size = { grow = 1 }, child = detail },
--   })
--   layout:toggle("detail")    -- hide or show a box
--   layout:maximize("list")    -- only this box, until called again
--
-- A box's `size` is cells, `"N%"`, `{ grow = n }` (a share of what is left)
-- or `"fit"` (what the content takes; for a node, its rendered height). A
-- plain node or component in the list is a box of its own: nodes fit,
-- components grow.

local class = require("rb.ui.kit.class")
local Component = class.Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.Box
---@field child rb.ui.kit.Component|table
---@field name? string
---@field size? integer|string|{ grow: integer }
---@field min? integer
---@field max? integer
---@field border? "none"|"plain"|"rounded"|"double"|"thick"|"horizontal"
---@field title? string
---@field padding? integer|integer[] n, {v, h} or {top, right, bottom, left}
---@field hidden? boolean

---@class rb.ui.kit.LayoutOpts
---@field dir? "col"|"row" Default "col".
---@field gap? integer Cells between boxes.
---@field [integer] rb.ui.kit.Box|rb.ui.kit.Component|table

---@class rb.ui.kit.Layout: rb.ui.kit.Component
---@field boxes rb.ui.kit.Box[]
---@field focus_index integer The box that takes actions first.
local Layout = Component:extend("Layout")

local M = { Layout = Layout }

local function is_box(value)
  return type(value) == "table" and value.child ~= nil and not class.is_component(value)
end

---@param opts rb.ui.kit.LayoutOpts
function Layout:init(opts)
  Layout.super.init(self, opts)
  self.dir = self.opts.dir or "col"
  self.boxes = {}
  for _, entry in ipairs(self.opts) do
    local box
    if is_box(entry) then
      box = entry
    elseif class.is_component(entry) then
      box = { child = entry, size = { grow = 1 } }
    else
      box = { child = entry, size = "fit" }
    end
    self:adopt(box.child)
    self.boxes[#self.boxes + 1] = box
  end
  self.focus_index = 1
  self._maximized = nil
  for i, box in ipairs(self.boxes) do
    if class.is_component(box.child) and next(box.child:actions()) then
      self.focus_index = i
      break
    end
  end
end

---The box named `name`.
---@param name string
---@return rb.ui.kit.Box?
function Layout:box(name)
  for _, box in ipairs(self.boxes) do
    if box.name == name then
      return box
    end
  end
  return nil
end

---Hide box `name`, or show it again.
---@param name string
---@param hidden boolean? Set instead of flip.
function Layout:toggle(name, hidden)
  local box = self:box(name)
  if box then
    if hidden == nil then
      box.hidden = not box.hidden
    else
      box.hidden = hidden
    end
    self:redraw()
  end
end

---Show only box `name`; called again, show every box.
---@param name string
function Layout:maximize(name)
  self._maximized = self._maximized ~= name and name or nil
  self:redraw()
end

function Layout:_visible()
  local out = {}
  for _, box in ipairs(self.boxes) do
    if self._maximized then
      if box.name == self._maximized then
        out[#out + 1] = box
      end
    elseif not box.hidden then
      out[#out + 1] = box
    end
  end
  return out
end

function Layout:children()
  local out = {}
  for _, box in ipairs(self.boxes) do
    if class.is_component(box.child) then
      out[#out + 1] = box.child
    end
  end
  return out
end

function Layout:focused_child()
  local box = self.boxes[self.focus_index]
  return box and class.is_component(box.child) and box.child or nil
end

-- Move the focus to the next box that takes actions and is shown.
function Layout:_cycle(step)
  local n = #self.boxes
  local index = self.focus_index
  for _ = 1, n do
    index = (index - 1 + step) % n + 1
    local box = self.boxes[index]
    if not box.hidden and class.is_component(box.child) and next(box.child:actions()) then
      local old = self:focused_child()
      if old then
        old:blur()
      end
      self.focus_index = index
      box.child:focus()
      return true
    end
  end
  return false
end

Layout.ACTIONS = {
  focus_next = function(self) return self:_cycle(1) end,
  focus_prev = function(self) return self:_cycle(-1) end,
}

local function padding_of(p)
  if type(p) == "number" then
    return p, p, p, p
  elseif type(p) == "table" then
    if #p == 2 then
      return p[1], p[2], p[1], p[2]
    elseif #p == 4 then
      return p[1], p[2], p[3], p[4]
    end
  end
  return 0, 0, 0, 0
end

-- Cells the chrome of `box` takes: across, then along the column.
local function chrome(box)
  local top, right, bottom, left = padding_of(box.padding)
  local border = box.border and box.border ~= "none" and 1 or 0
  local side = (box.border == "horizontal") and 0 or border
  return left + right + side * 2, top + bottom + border * 2
end

local function render_child(child, ctx, width, height)
  if class.is_component(child) then
    return child:render(class.with_area(ctx, width, height))
  end
  return child
end

-- The content size of a `fit` box along the axis.
function Layout:_fit(box, ctx, width, height)
  local across, along = chrome(box)
  if self.dir == "col" then
    local inner = math.max(1, width - across)
    local node = render_child(box.child, ctx, inner, height)
    return rb.ui.renderer.height(node, inner) + along, node
  end
  local child = box.child
  if text.is_line(child) then
    return child:width() + across
  end
  if type(child) == "table" and child.kind == "text" then
    return text.width(child.text or "") + across
  end
  return math.max(1, width // math.max(1, #self.boxes))
end

-- The size of each box along the axis.
function Layout:_sizes(boxes, ctx, width, height)
  local total = self.dir == "col" and height or width
  local gap = self.opts.gap or 0
  local avail = math.max(0, total - gap * math.max(0, #boxes - 1))
  local sizes, grow_total, used, nodes = {}, 0, 0, {}
  for i, box in ipairs(boxes) do
    local size = box.size or (class.is_component(box.child) and { grow = 1 } or "fit")
    local n = 0
    if type(size) == "table" then
      grow_total = grow_total + (size.grow or 1)
    elseif type(size) == "string" and size:match("^%d+%%$") then
      n = math.floor(avail * tonumber(size:sub(1, -2)) / 100)
    elseif size == "fit" then
      n, nodes[i] = self:_fit(box, ctx, width, height)
    else
      n = math.tointeger(size) or 0
    end
    if box.min then
      n = math.max(n, box.min)
    end
    if box.max then
      n = math.min(n, box.max)
    end
    sizes[i] = n
    used = used + n
  end
  local rest = math.max(0, avail - used)
  if grow_total > 0 then
    local given, last = 0, nil
    for i, box in ipairs(boxes) do
      local size = box.size or (class.is_component(box.child) and { grow = 1 } or "fit")
      if type(size) == "table" then
        local share = math.floor(rest * (size.grow or 1) / grow_total)
        if box.max then
          share = math.min(share, box.max)
        end
        sizes[i] = math.max(box.min or 0, share)
        given = given + sizes[i]
        last = i
      end
    end
    if last and not boxes[last].max then
      sizes[last] = sizes[last] + math.max(0, rest - given)
    end
  end
  -- Too much: the last boxes give up their cells first.
  local over = used - avail
  for i = #sizes, 1, -1 do
    if over <= 0 then
      break
    end
    local take = math.min(over, sizes[i])
    sizes[i] = sizes[i] - take
    over = over - take
  end
  return sizes, nodes
end

local function pad_node(node, box, width, height)
  local top, right, bottom, left = padding_of(box.padding)
  if top + right + bottom + left == 0 then
    return node
  end
  local inner_w = math.max(0, width - left - right)
  local inner_h = math.max(0, height - top - bottom)
  local row = {
    kind = "hstack",
    children = { { kind = "text", text = "" }, node, { kind = "text", text = "" } },
    constraints = { "fixed:" .. left, "fixed:" .. inner_w, "fixed:" .. right },
  }
  return {
    kind = "vstack",
    children = { { kind = "spacer", height = top }, row, { kind = "spacer", height = bottom } },
    constraints = { "fixed:" .. top, "fixed:" .. inner_h, "fixed:" .. bottom },
  }
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function Layout:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local height = math.max(1, math.tointeger(area.height) or 1)
  local boxes = self:_visible()
  local sizes, fitted = self:_sizes(boxes, ctx, width, height)
  local children, constraints = {}, {}
  local gap = self.opts.gap or 0
  for i, box in ipairs(boxes) do
    if i > 1 and gap > 0 then
      children[#children + 1] = { kind = "spacer", height = gap }
      constraints[#constraints + 1] = "fixed:" .. gap
    end
    local w = self.dir == "col" and width or sizes[i]
    local h = self.dir == "col" and sizes[i] or height
    local across, along = chrome(box)
    local inner_w, inner_h = math.max(0, w - across), math.max(0, h - along)
    local top, right, bottom, left = padding_of(box.padding)
    local node = fitted[i] or render_child(box.child, ctx, inner_w, inner_h)
    node = pad_node(node, box, inner_w + left + right, inner_h + top + bottom)
    if box.border and box.border ~= "none" then
      local focused = self.boxes[self.focus_index] == box and #self:children() > 1
      node = {
        kind = "card",
        border = box.border,
        title = box.title,
        style = focused and "ui.border.focus" or "ui.border",
        title_style = "ui.title",
        children = { node },
      }
    end
    children[#children + 1] = node
    constraints[#constraints + 1] = "fixed:" .. sizes[i]
  end
  return {
    kind = self.dir == "col" and "vstack" or "hstack",
    children = children,
    constraints = constraints,
  }
end

---A column of boxes.
---@param opts rb.ui.kit.LayoutOpts
---@return rb.ui.kit.Layout
function M.col(opts)
  opts = opts or {}
  opts.dir = "col"
  return Layout.new(opts)
end

---A row of boxes.
---@param opts rb.ui.kit.LayoutOpts
---@return rb.ui.kit.Layout
function M.row(opts)
  opts = opts or {}
  opts.dir = "row"
  return Layout.new(opts)
end

return M
