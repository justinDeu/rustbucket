-- Menu: a List of choices, each with an optional hotkey that picks it at
-- once. The hotkey shows at the right edge of its row.
--
--   local kit = rb.ui.kit
--   local menu = kit.Menu.new({ items = {
--     kit.Menu.item("Open", { key = "o", desc = "in this view", value = "open" }),
--     kit.Menu.separator("danger"),
--     kit.Menu.item("Delete", { key = "d", value = "delete" }),
--   } })
--   menu:on("submit", function(_, item, ctx) return run(item.value, ctx) end)
--   kit.Win.new({ style = "dialog", title = "file", child = menu }):mount()
--
-- A plain string in `items` is an item with that text. Enter picks the
-- selected item, a hotkey the item it names. A `submit` handler may return a
-- command result (`ctx.ipc.request(...)`); the key hands it to the host.

local List = require("rb.ui.kit.list")
local Win = require("rb.ui.kit.win")
local keys_mod = require("rb.ui.kit.keys")

---@class rb.ui.kit.MenuItemOpts
---@field key? string A hotkey in keymap notation that picks the item.
---@field desc? string Dim text after the label.
---@field value? any
---@field id? string|integer
---@field icon? string
---@field disabled? boolean
---@field section? string

---@class rb.ui.kit.MenuOpts: rb.ui.kit.ListOpts
---@field items? (rb.ui.kit.ListItem|string)[]
---@field hotkeys? boolean Bind the items' keys. Default true.

---@class rb.ui.kit.Menu: rb.ui.kit.List
local Menu = List:extend("Menu")

---An item: `text`, with a hotkey, a description and a value.
---@param text string
---@param opts rb.ui.kit.MenuItemOpts?
---@return rb.ui.kit.ListItem
function Menu.item(text, opts)
  opts = opts or {}
  return {
    id = opts.id,
    text = text,
    key = opts.key,
    detail = opts.desc,
    hint = opts.key and keys_mod.label(opts.key) or nil,
    value = opts.value,
    icon = opts.icon,
    disabled = opts.disabled,
    section = opts.section,
  }
end

---A rule between items, with `text` in it when given.
---@param text string?
---@return rb.ui.kit.ListItem
function Menu.separator(text)
  return { separator = true, text = text }
end

local function normalize(items)
  local out = {}
  for i, item in ipairs(items or {}) do
    if type(item) == "string" then
      out[i] = Menu.item(item)
    else
      if item.key and item.hint == nil then
        item.hint = keys_mod.label(item.key)
      end
      out[i] = item
    end
  end
  return out
end

---@param opts rb.ui.kit.MenuOpts?
function Menu:init(opts)
  opts = opts or {}
  opts.items = normalize(opts.items)
  Menu.super.init(self, opts)
end

---Replace the items: strings become items, as in `new`. New hotkeys reach a
---mounted window through `update`; a panel that holds the menu binds them
---again on the `keys_changed` event `set_items` emits.
---@param items (rb.ui.kit.ListItem|string)[]
---@param selected any?
function Menu:set_items(items, selected)
  Menu.super.set_items(self, normalize(items), selected)
  local win = self:window()
  if win and win:is(Win) and win:is_mounted() and self._bound then
    win:update({ keys = win.opts.keys or {} })
  end
end

---Pick the item at `index`: select it and submit it. Returns the command
---result a `submit` handler returned.
---@param index integer
---@param ctx table?
---@return table? result
function Menu:pick(index, ctx)
  local item = self._items[index]
  if not item or item.separator or item.disabled then
    return nil
  end
  self:select(index, true)
  return self:submit(ctx)
end

---The items' hotkeys: each picks its item.
---@return table<string, any>?
function Menu:keys()
  if self.opts.hotkeys == false then
    return nil
  end
  local out
  for index, item in ipairs(self._items) do
    if item.key and not item.separator then
      out = out or {}
      out[item.key] = function(ctx)
        return self:pick(index, ctx)
      end
    end
  end
  self._bound = out ~= nil
  return out
end

return Menu
