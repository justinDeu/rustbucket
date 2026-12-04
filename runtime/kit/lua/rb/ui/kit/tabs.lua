-- Tabs: a row of labels over the active tab's component. `Tab`/`S-Tab`,
-- `h`/`l` and `1`..`9` switch. A tab can carry a badge, such as a count of
-- problems, in a level's color.
--
--   local tabs = rb.ui.kit.Tabs.new({ tabs = {
--     { id = "all", label = "All", component = rb.ui.kit.Scroll.new({ rows = all }) },
--     { id = "errors", label = "Errors", badge = 3, badge_level = "err", component = errors },
--   } })
--   tabs:on("change", function(_, tab) end)

local class = require("rb.ui.kit.class")
local Component = class.Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.Tab
---@field id string
---@field label string
---@field badge? string|integer Shown after the label. nil or 0 shows none.
---@field badge_level? "ok"|"info"|"warn"|"err" Default "info".
---@field component rb.ui.kit.Component

---@class rb.ui.kit.TabsOpts
---@field tabs rb.ui.kit.Tab[]
---@field active? string|integer The tab shown first, by id or index.
---@field styles? { active?: string, inactive?: string, indicator?: string, rule?: string }

---@class rb.ui.kit.Tabs: rb.ui.kit.Component
---@field index integer The active tab, from 1.
local Tabs = Component:extend("Tabs")

---@param opts rb.ui.kit.TabsOpts
function Tabs:init(opts)
  Tabs.super.init(self, opts)
  self.index = 1
  self:set_tabs(self.opts.tabs or {})
  if self.opts.active ~= nil then
    self:select(self.opts.active, true)
  end
end

---Replace the tabs. The active tab stays by id when it is still there.
---@param tabs rb.ui.kit.Tab[]
function Tabs:set_tabs(tabs)
  local active = self._tabs and self._tabs[self.index]
  self._tabs = tabs
  for _, tab in ipairs(tabs) do
    self:adopt(tab.component)
  end
  self.index = 1
  if active then
    self:select(active.id, true)
  end
  self:redraw()
end

---The tabs.
---@return rb.ui.kit.Tab[]
function Tabs:tabs()
  return self._tabs
end

---The active tab.
---@return rb.ui.kit.Tab?
function Tabs:active()
  return self._tabs[self.index]
end

---The tab with id `id`.
---@param id string
---@return rb.ui.kit.Tab?, integer?
function Tabs:tab(id)
  for i, tab in ipairs(self._tabs) do
    if tab.id == id then
      return tab, i
    end
  end
  return nil
end

---Show the tab with id `id`, or at index `id`.
---@param id string|integer
---@param quiet boolean? Do not emit `change`.
---@return boolean found
function Tabs:select(id, quiet)
  local _, index = self:tab(id)
  if not index and math.type(id) == "integer" and self._tabs[id] then
    index = id
  end
  if not index then
    return false
  end
  local moved = index ~= self.index
  self.index = index
  if moved then
    if not quiet then
      self:emit("change", self._tabs[index], index)
    end
    self:redraw()
  end
  return true
end

---Set the badge of tab `id`.
---@param id string
---@param badge string|integer|nil
---@param level ("ok"|"info"|"warn"|"err")?
function Tabs:set_badge(id, badge, level)
  local tab = self:tab(id)
  if tab then
    tab.badge = badge
    tab.badge_level = level or tab.badge_level
    self:redraw()
  end
end

---Move `delta` tabs, round the ends.
---@param delta integer
function Tabs:cycle(delta)
  local n = #self._tabs
  if n > 0 then
    self:select((self.index - 1 + delta) % n + 1)
  end
end

function Tabs:children()
  local out = {}
  for i, tab in ipairs(self._tabs) do
    out[i] = tab.component
  end
  return out
end

function Tabs:focused_child()
  local tab = self._tabs[self.index]
  return tab and tab.component
end

Tabs.ACTIONS = {
  tab_next = function(self) self:cycle(1) end,
  tab_prev = function(self) self:cycle(-1) end,
}
for i = 1, 9 do
  Tabs.ACTIONS["tab_" .. i] = function(self)
    if not self._tabs[i] then
      return false
    end
    self:select(i)
  end
end

local function has_badge(tab)
  return tab.badge ~= nil and tab.badge ~= 0 and tab.badge ~= ""
end

-- The label row and the indicator row under it.
function Tabs:_header(width)
  local active_style = self:style("active", "ui.tabs.active")
  local inactive_style = self:style("inactive", "ui.tabs.inactive")
  local cells = {}
  for i, tab in ipairs(self._tabs) do
    local label = "  " .. tab.label .. "  "
    local badge = has_badge(tab) and text.badge(tab.badge, tab.badge_level) or nil
    local w = text.width(label) + (badge and text.width(badge.text) + 1 or 0)
    cells[i] = { label = label, badge = badge, width = w, active = i == self.index }
  end
  -- Drop tabs from the left until the active one fits.
  local first = 1
  local function total(from)
    local sum = 0
    for i = from, #cells do
      sum = sum + cells[i].width
    end
    return sum
  end
  while first < self.index and total(first) > width do
    first = first + 1
  end
  local labels = text.line()
  local under = text.line()
  local used = 0
  if first > 1 then
    labels:append("‹", "ui.muted")
    under:append("─", self:style("rule", "ui.tabs.rule"))
    used = 1
  end
  for i = first, #cells do
    local cell = cells[i]
    if used + cell.width > width then
      break
    end
    local style = cell.active and active_style or inactive_style
    if cell.badge then
      labels:append(cell.label:sub(1, -3), style)
      labels:append(" ", style)
      labels:append(cell.badge.text, cell.badge.style)
      labels:append("  ", style)
    else
      labels:append(cell.label, style)
    end
    if cell.active then
      under:append(string.rep("━", cell.width), self:style("indicator", "ui.tabs.indicator"))
    else
      under:append(string.rep("─", cell.width), self:style("rule", "ui.tabs.rule"))
    end
    used = used + cell.width
  end
  if used < width then
    under:append(string.rep("─", width - used), self:style("rule", "ui.tabs.rule"))
  end
  return labels, under
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function Tabs:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local height = math.max(1, math.tointeger(area.height) or 1)
  local labels, under = self:_header(width)
  local tab = self._tabs[self.index]
  if not tab or height <= 2 then
    return text.stack({ labels, under })
  end
  local body_height = height - 3
  local body = tab.component:render(class.with_area(ctx, width, body_height))
  return {
    kind = "vstack",
    children = { labels, under, { kind = "spacer", height = 1 }, body },
    constraints = { "fixed:1", "fixed:1", "fixed:1", "fixed:" .. body_height },
  }
end

return Tabs
