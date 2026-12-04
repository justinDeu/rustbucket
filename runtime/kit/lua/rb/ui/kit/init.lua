-- rb.ui.kit: the component library of the UI, over the window host
-- `rb.ui.win`. Each field loads its module on first use, so a UI that opens
-- no kit window pays for none of it.
--
--   local kit = rb.ui.kit
--   kit.Win.new({ style = "dialog", title = "hello", child = kit.Scroll.new({ rows = { "hi" } }) }):mount()
--
-- Classes: Component, Win, Layout, Scroll, List, Menu, Tabs, Table, Tree,
-- Gauge, Spinner, Markdown, KeyHints, Input, Prompt, Pick, Confirm, Panel. Modules: text, layout,
-- keys, styles, gauge, class, clue, Select. `panel(id, component, opts)`
-- registers a component as a layout panel. Every class is a plain table:
-- patch a method and every instance takes it.

local M = {}

-- field = { module, field of the module or nil for the module itself }
local LAZY = {
  class = { "rb.ui.kit.class" },
  Component = { "rb.ui.kit.class", "Component" },
  text = { "rb.ui.kit.text" },
  Line = { "rb.ui.kit.text", "Line" },
  keys = { "rb.ui.kit.keys" },
  styles = { "rb.ui.kit.styles" },
  layout = { "rb.ui.kit.layout" },
  Layout = { "rb.ui.kit.layout", "Layout" },
  Win = { "rb.ui.kit.win" },
  Scroll = { "rb.ui.kit.scroll" },
  List = { "rb.ui.kit.list" },
  Tabs = { "rb.ui.kit.tabs" },
  Table = { "rb.ui.kit.table" },
  gauge = { "rb.ui.kit.gauge" },
  Gauge = { "rb.ui.kit.gauge", "Gauge" },
  Spinner = { "rb.ui.kit.spinner" },
  Menu = { "rb.ui.kit.menu" },
  Confirm = { "rb.ui.kit.confirm" },
  Select = { "rb.ui.kit.select" },
  Tree = { "rb.ui.kit.tree" },
  Markdown = { "rb.ui.kit.markdown" },
  Input = { "rb.ui.kit.input" },
  Prompt = { "rb.ui.kit.prompt" },
  pick = { "rb.ui.kit.pick" },
  Pick = { "rb.ui.kit.pick", "Pick" },
  KeyHints = { "rb.ui.kit.key_hints" },
  clue = { "rb.ui.kit.clue" },
  panel = { "rb.ui.kit.panel" },
  Panel = { "rb.ui.kit.panel", "Panel" },
  zindex = { "rb.ui.kit.styles", "zindex" },
}

---What every kit window starts from. `defaults.keys` is the keys table;
---patch it in `init.lua`.
M.defaults = {}

setmetatable(M.defaults, {
  __index = function(self, name)
    if name == "keys" then
      local keys = require("rb.ui.kit.keys").defaults
      rawset(self, name, keys)
      return keys
    end
    return nil
  end,
})

setmetatable(M, {
  __index = function(self, name)
    local entry = LAZY[name]
    if not entry then
      return nil
    end
    local module = require(entry[1])
    local value = entry[2] and module[entry[2]] or module
    rawset(self, name, value)
    return value
  end,
})

return M
