-- Win: a kit window over `rb.ui.win`. It holds a component (`child`) or a
-- render function, turns kit action names in its keys into calls on the
-- component tree, builds the footer from the keys, and keeps its spec so it
-- can be mounted again after it closed.
--
--   local w = rb.ui.kit.Win.new({
--     style = "dialog", title = "status",
--     child = rb.ui.kit.Scroll.new({ rows = rows }),
--     keys = { r = { function() reload() end, desc = "reload" } },
--   })
--   w:mount()
--   w:update({ title = "status (stale)" })
--   w:on("close", function() end)
--
-- Events: `mount`, `unmount`, `close`, `show`, `hide`, `focus`, `blur`,
-- `resize`, `key` (an unbound key: `key`, `char`), and every event of the
-- components inside it.

local class = require("rb.ui.kit.class")
local Component = class.Component
local keys_mod = require("rb.ui.kit.keys")
local styles = require("rb.ui.kit.styles")
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.WinOpts: rb.ui.WinOpts
---@field style? string A preset of `rb.ui.kit.styles.presets`.
---@field child? rb.ui.kit.Component What the window shows.
---@field render? fun(self: rb.ui.kit.Win, ctx: rb.ui.WinCtx): table|rb.ui.kit.Component Instead of `child`.
---@field keys? table<string, any> Kit keys: kit action names, host actions, functions or `false`.
---@field default_keys? boolean Start from `rb.ui.kit.defaults.keys`. Default true.
---@field on_input? fun(ctx: rb.ui.WinCtx, ev: rb.ui.InputEvent): table? Events of the window's input fields, after the Input they belong to.

---@class rb.ui.kit.Win: rb.ui.kit.Component
---@field id integer? The host window, while mounted.
---@field child rb.ui.kit.Component?
---@field ctx rb.ui.WinCtx? The context of the last render.
local Win = Component:extend("Win")
Win._is_window = true

-- Fields of a kit window that are not `rb.ui.win.open` fields.
local KIT_ONLY = {
  style = true,
  child = true,
  render = true,
  keys = true,
  default_keys = true,
  on_close = true,
  on_resize = true,
  on_focus = true,
  on_blur = true,
  on_key = true,
  on_input = true,
}

---@param opts rb.ui.kit.WinOpts
function Win:init(opts)
  Win.super.init(self, opts)
  self.child = self:adopt(self.opts.child)
  self.id = nil
  self.ctx = nil
  self._help = false
end

function Win:children()
  return self.child and { self.child } or {}
end

---Whether the window is open.
---@return boolean
function Win:is_mounted()
  return self.id ~= nil
end

Win.ACTIONS = {
  close = function(self) self:unmount() end,
  cancel = function(self)
    self:emit("cancel")
    self:unmount()
  end,
  toggle_help = function(self)
    self._help = not self._help
    self:redraw()
  end,
}

---Run kit action `name`: the component tree first, then the window.
---@param name string
---@param ctx table?
---@return boolean
function Win:action(name, ctx)
  if self._help and name ~= "toggle_help" and name ~= "close" and name ~= "cancel" then
    self._help = false
    return true
  end
  if self.child then
    local handled, result = self.child:action(name, ctx)
    if handled then
      return true, result
    end
  end
  local fn = Win.ACTIONS[name]
  if fn then
    local result = fn(self, ctx)
    return true, type(result) == "table" and result or nil
  end
  return false
end

function Win:handles(name)
  if Win.ACTIONS[name] then
    return true
  end
  return self.child ~= nil and self.child:handles(name)
end

-- The kit keys of the window, before they become host keys.
function Win:_kit_keys()
  local defaults = self.opts.default_keys ~= false and require("rb.ui.kit").defaults.keys or nil
  local child_keys
  if self.child then
    local function collect(component, out)
      for _, child in ipairs(component:children()) do
        collect(child, out)
      end
      local own = component:keys()
      if own then
        for key, spec in pairs(own) do
          out[key] = spec
        end
      end
      return out
    end
    child_keys = collect(self.child, {})
  end
  return keys_mod.merge(defaults, child_keys, self.opts.keys)
end

-- The host keys and the footer line.
function Win:_host_keys()
  local explicit = {}
  for key in pairs(self.opts.keys or {}) do
    explicit[key] = true
  end
  local kit_keys = self:_kit_keys()
  self._keys = kit_keys
  local host = keys_mod.host_keys(kit_keys, function(name, ctx)
    local _, result = self:action(name, ctx)
    return result
  end, function(name)
    return self:handles(name)
  end, explicit)
  return host
end

-- The spec `rb.ui.win.open` gets.
function Win:_spec()
  local spec = styles.resolve(self.opts.style)
  for key, value in pairs(self.opts) do
    if not KIT_ONLY[key] then
      spec[key] = value
    end
  end
  spec.keys = self:_host_keys()
  if spec.footer == "keys" then
    spec.footer = keys_mod.footer(spec.keys) or false
    if spec.footer == false then
      spec.footer = nil
    end
  end
  local user = self.opts
  spec.render = function(ctx)
    return self:_render(ctx)
  end
  spec.on_close = function(ctx)
    self.id = nil
    self:emit("close", ctx)
    if user.on_close then
      user.on_close(ctx)
    end
  end
  spec.on_resize = function(ctx)
    self:emit("resize", ctx)
    if user.on_resize then
      user.on_resize(ctx)
    end
  end
  spec.on_focus = function(ctx)
    self.focused = true
    self:emit("focus", ctx)
    if user.on_focus then
      user.on_focus(ctx)
    end
  end
  spec.on_blur = function(ctx)
    self.focused = false
    self:emit("blur", ctx)
    if user.on_blur then
      user.on_blur(ctx)
    end
  end
  local on_input = self:_on_input()
  if on_input then
    spec.on_input = on_input
  end
  self._input_bound = on_input ~= nil
  spec.on_key = function(ctx, key, char)
    if user.on_key and user.on_key(ctx, key, char) then
      return true
    end
    local node = self.child
    while node do
      if type(node.on_key) == "function" and node:on_key(key, char, ctx) then
        return true
      end
      node = node:focused_child()
    end
    self:emit("key", key, char)
    return false
  end
  return spec
end

-- The host's `on_input` when the window holds an Input or the caller set
-- one: events go to the Input with their id, then to the caller's.
function Win:_on_input()
  local has = self.child ~= nil and next(require("rb.ui.kit.input").collect(self.child)) ~= nil
  if not has and not self.opts.on_input then
    return nil
  end
  return require("rb.ui.kit.input").dispatcher(function()
    return self.child
  end, self.opts.on_input)
end

-- The help screen: every key that does something, with what it does.
function Win:_help_node(ctx)
  local rows = {}
  for key, spec in pairs(self._keys or {}) do
    if spec ~= false then
      local action, desc = spec, nil
      if type(spec) == "table" then
        action, desc = spec[1], spec.desc
      end
      local what = keys_mod.actions[action]
      local live = type(action) == "function"
        or (type(action) == "string" and (not keys_mod.actions[action] or self:handles(action)))
      if live then
        rows[#rows + 1] = { keys_mod.label(key), what or desc or (type(action) == "string" and action) or "custom" }
      end
    end
  end
  table.sort(rows, function(a, b)
    if a[2] ~= b[2] then
      return a[2] < b[2]
    end
    return a[1] < b[1]
  end)
  local width = ctx.area and ctx.area.width or 60
  local lines = { text.rule(width, { text = "keys" }) }
  for _, line in ipairs(text.kv_lines(rows, { width = width, key_style = "ui.key", value_style = "ui.key.desc" })) do
    lines[#lines + 1] = line
  end
  return text.stack(lines)
end

---The node for `ctx`: the help screen, `render`, or the child.
---@param ctx rb.ui.WinCtx
---@return table
function Win:render(ctx)
  if self._help then
    return self:_help_node(ctx)
  end
  local node
  if self.opts.render then
    node = self.opts.render(self, ctx)
  elseif self.child then
    node = self.child
  else
    node = { kind = "text", text = "" }
  end
  if class.is_component(node) then
    if node ~= self.child and node.parent == nil then
      self:adopt(node)
    end
    node = node:render(ctx)
  end
  return node
end

function Win:_render(ctx)
  self.ctx = ctx
  self._rendering = true
  local ok, node = pcall(self.render, self, ctx)
  self._rendering = false
  if not ok then
    error(node, 0)
  end
  return node
end

---Open the window. A mounted window is left as it is.
---@return rb.ui.kit.Win
function Win:mount()
  if self.id then
    return self
  end
  self.id = rb.ui.win.open(self:_spec())
  self:emit("mount")
  return self
end

---Close the window. `close` fires as the host closes it.
---@return rb.ui.kit.Win
function Win:unmount()
  if self.id then
    local id = self.id
    self:emit("unmount")
    rb.ui.win.close(id)
    self.id = nil
  end
  return self
end

Win.close = Win.unmount

---Change fields of the window: geometry, chrome, keys. The window keeps them
---for a later mount. `keys` replaces the kit keys and rebuilds the footer.
---@param patch rb.ui.kit.WinOpts
function Win:update(patch)
  local host = {}
  for key, value in pairs(patch) do
    self.opts[key] = value
    if key == "child" then
      self.child = self:adopt(value)
    elseif not KIT_ONLY[key] then
      host[key] = value
    end
  end
  if patch.child ~= nil or patch.on_input ~= nil then
    local on_input = self:_on_input()
    if on_input then
      host.on_input = on_input
    elseif self._input_bound then
      host.on_input = false
    end
    self._input_bound = on_input ~= nil
  end
  if patch.keys ~= nil or patch.child ~= nil then
    host.keys = self:_host_keys()
    if (self.opts.footer or styles.resolve(self.opts.style).footer) == "keys" then
      host.footer = keys_mod.footer(host.keys) or false
    end
  end
  if patch.footer == "keys" then
    host.footer = keys_mod.footer(self:_host_keys()) or false
  end
  if self.id and next(host) then
    rb.ui.win.update(self.id, host)
  end
end

---Render again at the next frame (for `redraw = "manual"` and `"state"`).
function Win:redraw()
  if self.id and not self._rendering then
    rb.ui.win.redraw(self.id)
  end
end

function Win:show()
  if self.id then
    rb.ui.win.show(self.id)
    self:emit("show")
  end
end

function Win:hide()
  if self.id then
    rb.ui.win.hide(self.id)
    self:emit("hide")
  end
end

function Win:focus()
  if self.id then
    rb.ui.win.focus(self.id)
  end
end

---Where the host drew it last frame.
---@return rb.ui.WinInfo?
function Win:info()
  return self.id and rb.ui.win.info(self.id) or nil
end

return Win
