-- Classes of the kit: plain tables with metatables, so a user patches a method
-- (`rb.ui.kit.List.render = ...`) as they would a Neovim plugin's.
--
--   local Badge = rb.ui.kit.Component:extend("Badge")
--   function Badge:init(opts) Badge.super.init(self, opts) self.text = opts.text end
--   function Badge:render(ctx) return rb.ui.kit.text.badge(self.text, self.opts.level) end
--   local b = Badge.new({ text = "3", level = "warn" })

local M = {}

---@class rb.ui.kit.Object
---@field class rb.ui.kit.Object The class an instance was made from.
---@field super rb.ui.kit.Object The class this one extends.
---@field name string The class name, for errors and `/health`.
local Object = { name = "Object" }
Object.__index = Object
Object.class = Object

---A class that extends this one. Its `new(...)` makes an instance and calls
---`init(...)` on it.
---@param name string
---@return table
function Object:extend(name)
  local class = setmetatable({}, { __index = self })
  class.__index = class
  class.__tostring = self.__tostring
  class.super = self
  class.name = name or "Anonymous"
  class.class = class
  class.new = function(...)
    local object = setmetatable({}, class)
    object:init(...)
    return object
  end
  return class
end

function Object:init() end

---Whether this instance or class is `class` or extends it.
---@param class table
---@return boolean
function Object:is(class)
  local current = self.class
  while current do
    if current == class then
      return true
    end
    current = current.super
  end
  return false
end

Object.__tostring = function(self)
  return "kit." .. tostring(self.name)
end

M.Object = Object

---@class rb.ui.kit.Handle
---@field remove fun()

---@class rb.ui.kit.Component: rb.ui.kit.Object
---@field opts table The options the component was made with.
---@field parent rb.ui.kit.Component? The component that holds this one.
---@field focused boolean Whether it has the focus inside its window.
local Component = Object:extend("Component")

---@param opts table?
function Component:init(opts)
  self.opts = opts or {}
  self.parent = nil
  self.focused = false
  self._handlers = {}
end

---The render node for `ctx.area`. Every component overrides it.
---@param ctx table
---@return table
function Component:render(ctx)
  error("kit." .. self.name .. ":render is not implemented", 2)
end

---The children of this component, for actions, keys and focus.
---@return rb.ui.kit.Component[]
function Component:children()
  return {}
end

---Adopt `child`: its events bubble to this component and its redraws reach
---the window.
---@param child rb.ui.kit.Component?
---@return rb.ui.kit.Component?
function Component:adopt(child)
  if type(child) == "table" and type(child.is) == "function" and child:is(Component) then
    child.parent = self
  end
  return child
end

---The keys this component adds to its window, as a `keys` table of
---`rb.ui.win.open`: kit action names, functions or `{ action, desc = }`.
---A component whose keys can change after it was made emits `keys_changed`
---when they differ (`List:set_items` does, for the items' hotkeys): the
---window and the panel that hold it bind the new keys.
---@return table<string, any>?
function Component:keys()
  return nil
end

---The kit actions this component handles itself, by name: functions of
---`(self, ctx)` that return `false` when they did nothing. A class keeps them
---in `ACTIONS`, so `rb.ui.kit.List.ACTIONS.next = ...` changes every list.
---@return table<string, fun(self: rb.ui.kit.Component, ctx: table?): boolean?>
function Component:actions()
  return self.ACTIONS or {}
end

---Whether this component or one of its children handles kit action `name`.
---@param name string
---@return boolean
function Component:handles(name)
  if self:actions()[name] then
    return true
  end
  for _, child in ipairs(self:children()) do
    if child:handles(name) then
      return true
    end
  end
  return false
end

---Run kit action `name`. The focused child goes first, then this one.
---Returns true when something handled it, and the command result the
---action returned (a table), which the key that ran it hands to the host.
---@param name string
---@param ctx table?
---@return boolean handled
---@return table? result
function Component:action(name, ctx)
  local child = self:focused_child()
  if child then
    local handled, result = child:action(name, ctx)
    if handled then
      return true, result
    end
  end
  local fn = self:actions()[name]
  if fn then
    local result = fn(self, ctx)
    if result == false then
      return false
    end
    return true, type(result) == "table" and result or nil
  end
  return false
end

---The child that takes actions first: the first one by default.
---@return rb.ui.kit.Component?
function Component:focused_child()
  return self:children()[1]
end

---Listen to `event`. Events bubble from a component to the ones that hold it,
---so a window hears the list inside it.
---@param event string
---@param fn fun(self: rb.ui.kit.Component, ...: any)
---@return rb.ui.kit.Handle
function Component:on(event, fn)
  local list = self._handlers[event] or {}
  self._handlers[event] = list
  list[#list + 1] = fn
  return {
    remove = function()
      for i, f in ipairs(list) do
        if f == fn then
          table.remove(list, i)
          return
        end
      end
    end,
  }
end

---Emit `event` here, then on every component that holds this one. A handler
---that returns `false` stops it going further. A handler that returns a
---table stops it too: the table is a command result (`ctx.ipc.request(...)`)
---and `emit` returns it, so the key that caused the event hands it to the
---host.
---@param event string
---@param ... any
---@return table? result
function Component:emit(event, ...)
  local node = self
  while node do
    for _, fn in ipairs(node._handlers and node._handlers[event] or {}) do
      local result = fn(node, ...)
      if result == false then
        return nil
      elseif type(result) == "table" then
        return result
      end
    end
    node = node.parent
  end
  return nil
end

---The window that holds this component, or nil.
---@return rb.ui.kit.Win?
function Component:window()
  local node = self
  while node do
    if node._is_window then
      return node
    end
    node = node.parent
  end
  return nil
end

---Ask for a new render: the window that holds this component renders again
---at the next frame. Outside a window it does nothing: a panel renders at
---every frame.
function Component:redraw()
  local win = self:window()
  if win then
    win:redraw()
  end
end

---The theme style the component uses for `part`: the instance's `styles`,
---else `default`.
---@param part string
---@param default string
---@return string
function Component:style(part, default)
  local styles = self.opts.styles
  return type(styles) == "table" and styles[part] or default
end

function Component:focus()
  self.focused = true
  self:emit("focus")
end

function Component:blur()
  self.focused = false
  self:emit("blur")
end

M.Component = Component

---`ctx` for a part of its area: the same fields, with `area` replaced.
---@param ctx table
---@param width integer
---@param height integer
---@return table
function M.with_area(ctx, width, height)
  return setmetatable(
    { area = { width = math.max(0, width), height = math.max(0, height) } },
    { __index = ctx }
  )
end

---Whether `value` is a kit component.
---@param value any
---@return boolean
function M.is_component(value)
  return type(value) == "table" and type(value.is) == "function" and value:is(Component)
end

return M
