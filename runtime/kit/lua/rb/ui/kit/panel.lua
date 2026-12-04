-- kit.panel: a component as a layout panel. Its keys become keymap
-- bindings in the panel's context, so they work while the panel has the
-- focus (`rb.ui.focus.panel(id)`), and the panel renders the component again
-- only when something changed: a key it handled, `redraw()`, a new area or a
-- new session snapshot.
--
--   local list = rb.ui.kit.List.new({ items = items })
--   list:on("submit", function(_, item) open(item) end)
--   local panel = rb.ui.kit.panel("my_list", list, {
--     keys = { ["<Esc>"] = { function() rb.ui.focus.input() end, desc = "back" } },
--   })
--
-- Like `rb.ui.panel.register`, call it while the files load. A layout shows
-- the panel by id. A component that later changes its keys emits
-- `keys_changed` (`List:set_items` does, when the items' hotkeys differ) and
-- the panel binds again: the keys that went are unset, the new ones bound.

local class = require("rb.ui.kit.class")
local Component = class.Component
local keys_mod = require("rb.ui.kit.keys")

---@class rb.ui.kit.PanelOpts
---@field captures_keys? boolean Hold the keys nothing binds: the input's editing keys do nothing, and a printable key returns the focus to the input and is typed. Default true.
---@field keys? table<string, any> Kit keys on top of the defaults and the component's own.
---@field default_keys? boolean Start from `rb.ui.kit.defaults.keys`. Default true.
---@field mode? string The keymap mode the keys bind in. Default "insert".
---@field redraw? "state"|"manual"|"frame" When the component renders again. Default "state": on a new snapshot, too.
---@field label? string
---@field description? string
---@field group? string
---@field focusable? boolean
---@field min_width? integer
---@field min_height? integer
---@field input_context? string
---@field observation? boolean The keys work in a child's view as well.
---@field on_input? fun(ctx: table, ev: rb.ui.InputEvent): table? Events of the panel's input fields, after the Input they belong to.

---@class rb.ui.kit.Panel: rb.ui.kit.Component
---@field id string The panel id.
---@field child rb.ui.kit.Component
local Panel = Component:extend("Panel")
-- A panel holds its component as a window does: redraws stop here.
Panel._is_window = true

local REGISTER = { "label", "description", "group", "focusable", "min_width", "min_height", "input_context" }

---@param id string
---@param child rb.ui.kit.Component
---@param opts rb.ui.kit.PanelOpts?
function Panel:init(id, child, opts)
  Panel.super.init(self, opts)
  self.id = id
  self.child = self:adopt(child)
  self._dirty = true
  self._node = nil
  self._state = nil
  self._area = nil
  self._bound_keys = nil
  self._bound_host = nil
  -- A component whose keys changed (`keys_changed`, which List's `set_items`
  -- emits when the items' hotkeys differ) binds them again.
  self:on("keys_changed", function()
    self:rebind()
  end)
end

function Panel:children()
  return { self.child }
end

---Render again at the next frame.
function Panel:redraw()
  self._dirty = true
  if not self._rendering then
    rb.ui.request_redraw_after(50)
  end
end

---Whether the panel has the focus.
---@return boolean
function Panel:is_focused()
  local top = rb.ui.focus.get()
  return top.kind == "panel" and top.id == self.id
end

function Panel:render(ctx)
  local area = ctx.area or {}
  local w, h = area.width, area.height
  local mode = self.opts.redraw or "state"
  local focused = self:is_focused()
  local stale = self._dirty
    or mode == "frame"
    or not self._area
    or self._area.width ~= w
    or self._area.height ~= h
    or self._focused ~= focused
    or (mode == "state" and not rawequal(self._state, ctx.state))
  if not stale and self._node then
    return self._node
  end
  if focused ~= self.child.focused then
    if focused then
      self.child:focus()
    else
      self.child:blur()
    end
  end
  self._rendering = true
  local ok, node = pcall(self.child.render, self.child, ctx)
  self._rendering = false
  if not ok then
    error(node, 0)
  end
  self._node = node
  self._dirty = false
  self._area = { width = w, height = h }
  self._state = ctx.state
  self._focused = focused
  return node
end

-- The keys of the panel's tree as the keymap takes them: the defaults, the
-- components' own keys and the opts' `keys`, merged and resolved.
function Panel:_host_keys()
  local defaults = self.opts.default_keys ~= false and require("rb.ui.kit").defaults.keys or nil
  local own = {}
  local function collect(component)
    for _, c in ipairs(component:children()) do
      collect(c)
    end
    for key, spec in pairs(component:keys() or {}) do
      own[key] = spec
    end
  end
  collect(self.child)
  local explicit = {}
  for key in pairs(self.opts.keys or {}) do
    explicit[key] = true
  end
  return keys_mod.host_keys(keys_mod.merge(defaults, own, self.opts.keys), function(name, ctx)
    local _, result = self:action(name, ctx)
    self:redraw()
    return result
  end, function(name)
    return self.child:handles(name)
  end, explicit)
end

-- Set `key` in the panel's context. A function action goes to the keymap as
-- it is — the keymap keeps it whenever the call comes — wrapped so the panel
-- renders again after the key ran.
function Panel:_set_key(mode, key, spec)
  local action, desc = spec, nil
  if type(spec) == "table" then
    action, desc = spec[1], spec.desc
  end
  if action == "close" then
    -- A panel does not close: the key gives the focus back.
    action = function()
      rb.ui.focus.input()
    end
  end
  if type(action) == "function" then
    desc = desc or ("key " .. key .. " of panel " .. self.id)
    local fn = action
    action = function(ctx)
      local result = fn(ctx)
      self:redraw()
      return result
    end
  end
  rb.ui.keymap.set(mode, key, action, {
    context = self.id,
    desc = desc,
    observation = self.opts.observation,
  })
end

-- The keys of `host` that bind, as a set: everything but the dropped ones.
local function bindable(host)
  local set = {}
  for key, spec in pairs(host) do
    if spec ~= false then
      set[key] = true
    end
  end
  return set
end

-- Bind the kit keys in the panel's context, and remember what was bound:
-- `rebind` diffs against it.
function Panel:_bind()
  local host = self:_host_keys()
  local mode = self.opts.mode or "insert"
  for key, spec in pairs(host) do
    if spec ~= false then
      self:_set_key(mode, key, spec)
    end
  end
  self._bound_keys = bindable(host)
  self._bound_host = host
end

---Bind again after the component tree's keys changed: the keys that went are
---unset, the ones that are new or changed are set. A `keys_changed` event
---starts it, and the components emit one only when their keys differ, so
---nothing here runs per frame.
function Panel:rebind()
  if not self._bound_keys then
    return
  end
  local old = self._bound_host or {}
  local host = self:_host_keys()
  local mode = self.opts.mode or "insert"
  local bound = bindable(host)
  for key in pairs(self._bound_keys) do
    if not bound[key] then
      rb.ui.keymap.unset(mode, key, { context = self.id })
    end
  end
  for key, spec in pairs(host) do
    if spec ~= false and spec ~= old[key] then
      self:_set_key(mode, key, spec)
    end
  end
  self._bound_keys = bound
  self._bound_host = host
end

function Panel:action(name, ctx)
  local handled, result = self.child:action(name, ctx)
  return handled, result
end

---Register `component` as panel `id`. Returns the panel; `panel:redraw()`
---renders it again.
---@param id string
---@param component rb.ui.kit.Component
---@param opts rb.ui.kit.PanelOpts?
---@return rb.ui.kit.Panel
local function register(id, component, opts)
  if type(id) ~= "string" then
    error("rb.ui.kit.panel: id must be a string", 2)
  end
  if not class.is_component(component) then
    error("rb.ui.kit.panel: " .. id .. ": the component must be a kit component", 2)
  end
  opts = opts or {}
  local panel = Panel.new(id, component, opts)
  local spec = {
    captures_keys = opts.captures_keys ~= false,
    render = function(ctx)
      return panel:render(ctx)
    end,
  }
  for _, key in ipairs(REGISTER) do
    if opts[key] ~= nil then
      spec[key] = opts[key]
    end
  end
  local Input = require("rb.ui.kit.input")
  if opts.on_input or next(Input.collect(component)) then
    spec.on_input = Input.dispatcher(function()
      return panel.child
    end, opts.on_input)
  end
  rb.ui.panel.register(id, spec)
  panel:_bind()
  return panel
end

return setmetatable({ Panel = Panel, register = register }, {
  __call = function(_, ...)
    return register(...)
  end,
})
