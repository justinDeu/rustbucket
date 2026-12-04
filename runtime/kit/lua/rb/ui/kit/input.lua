-- Input: a text field over the host's `input` node. The host owns the value
-- and the cursor and edits them in Rust (Unicode, words, paste, history), so
-- typing costs no Lua and no render. Lua hears `change`, `submit` and
-- `cancel`, and reads or sets the value through `rb.ui.field`.
--
--   local name = rb.ui.kit.Input.new({ prompt = "name ", placeholder = "a branch", history = "branch" })
--   name:on("submit", function(_, value, ctx) return create(value, ctx) end)
--   rb.ui.kit.Win.new({ style = "dialog", title = "new branch", child = name }):mount()
--
-- The field works in a kit Win and in a kit panel that hold it when they
-- mount (as a child, in a Layout or a Tabs). Events: `change`, `submit` and
-- `cancel`, each with the value and `ctx`. A `submit` handler may return a
-- command result.

local Component = require("rb.ui.kit.class").Component

---@class rb.ui.kit.InputOpts
---@field id? string The field's id in its window, 1 to 64 bytes. Default `input`, `input2`, ...
---@field prompt? string Drawn before the text.
---@field default? string The value the field starts with.
---@field placeholder? string Drawn while the value is empty.
---@field multiline? boolean Default false.
---@field min_height? integer Rows, multiline only. Default 1.
---@field max_height? integer Rows, multiline only. Default 8.
---@field focus? boolean The field that takes the keys when a window has several.
---@field history? string A host history ring by name: Up and Down recall.
---@field secret? boolean Draw `*` for each character.
---@field max_bytes? integer Default 65536.
---@field on_change? fun(value: string, ctx: table)
---@field on_submit? fun(value: string, ctx: table): table?
---@field on_cancel? fun(value: string, ctx: table)
---@field styles? { input?: string, prompt?: string, placeholder?: string }

---@class rb.ui.kit.Input: rb.ui.kit.Component
---@field id string
local Input = Component:extend("Input")

local count = 0

---@param opts rb.ui.kit.InputOpts?
function Input:init(opts)
  Input.super.init(self, opts)
  local id = self.opts.id
  if id == nil then
    count = count + 1
    id = count == 1 and "input" or ("input" .. count)
  end
  if type(id) ~= "string" or #id < 1 or #id > 64 or id:find("%c") then
    error("kit.Input: id must be 1 to 64 bytes with no control characters", 3)
  end
  self.id = id
  self._node = nil
end

-- The window or panel id the host keys the field's state by.
function Input:_owner()
  local host = self:window()
  if not host then
    return nil
  end
  if host.id ~= nil then
    return host.id
  end
  return nil
end

---The value: the host's, else `default`.
---@return string
function Input:value()
  local owner = self:_owner()
  if owner ~= nil then
    local field = rb.ui.field.get(owner, self.id)
    if field then
      return field.value
    end
  end
  return self.opts.default or ""
end

---The cursor, a 0-based byte offset, or nil before the host has the field.
---@return integer?
function Input:cursor()
  local owner = self:_owner()
  local field = owner ~= nil and rb.ui.field.get(owner, self.id) or nil
  return field and field.cursor or nil
end

---Replace the value; the cursor goes to `cursor` or the end. No event fires.
---Before the field is on screen it changes `default`.
---@param value string
---@param cursor integer?
function Input:set_value(value, cursor)
  value = tostring(value or "")
  local owner = self:_owner()
  if owner ~= nil then
    rb.ui.field.set(owner, self.id, value, cursor)
  else
    self.opts.default = value
    self._node = nil
  end
end

---Clear the value.
function Input:clear()
  self:set_value("")
end

local NODE_FIELDS = {
  "prompt", "default", "placeholder", "multiline", "min_height", "max_height",
  "focus", "history", "secret", "max_bytes",
}

---The `input` node. It does not change while the value does: the host
---paints the value from its own state.
---@return table
function Input:render(_ctx)
  if self._node then
    return self._node
  end
  local node = { kind = "input", id = self.id }
  for _, key in ipairs(NODE_FIELDS) do
    if self.opts[key] ~= nil then
      node[key] = self.opts[key]
    end
  end
  node.style = self:style("input", "ui.input")
  node.prompt_style = self:style("prompt", "ui.input.prompt")
  node.placeholder_style = self:style("placeholder", "ui.input.placeholder")
  self._node = node
  return node
end

---Change fields of the node (`prompt`, `placeholder`, ...). The value stays.
---@param patch rb.ui.kit.InputOpts
function Input:update(patch)
  for key, value in pairs(patch) do
    self.opts[key] = value
  end
  self._node = nil
  self:redraw()
end

---Handle a host event: `change`, `submit` or `cancel`. Returns the command
---result a handler returned.
---@param ev rb.ui.InputEvent
---@param ctx table
---@return table? result
function Input:handle(ev, ctx)
  local kind = ev.kind
  local value = ev.value or ""
  local hook = self.opts["on_" .. kind]
  local result
  if hook then
    result = hook(value, ctx)
  end
  local emitted = self:emit(kind, value, ctx)
  if type(result) == "table" then
    return result
  end
  return emitted
end

---Every Input in a component tree, by id.
---@param root rb.ui.kit.Component?
---@return table<string, rb.ui.kit.Input>
function Input.collect(root)
  local out = {}
  local function walk(component)
    if component:is(Input) then
      out[component.id] = component
    end
    for _, child in ipairs(component:children()) do
      walk(child)
    end
  end
  if root then
    walk(root)
  end
  return out
end

---An `on_input(ctx, ev)` for a window or panel holding `root`: it hands
---each event to the Input with the event's id, then to `user`.
---@param root fun(): rb.ui.kit.Component?
---@param user fun(ctx: table, ev: rb.ui.InputEvent): table?
---@return fun(ctx: table, ev: rb.ui.InputEvent): table?
function Input.dispatcher(root, user)
  return function(ctx, ev)
    local input = Input.collect(root())[ev.id]
    local result
    if input then
      result = input:handle(ev, ctx)
    end
    if user then
      local own = user(ctx, ev)
      if type(own) == "table" then
        result = own
      end
    end
    return result
  end
end

return Input
