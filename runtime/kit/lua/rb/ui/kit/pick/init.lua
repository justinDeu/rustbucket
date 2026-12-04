-- Pick: a picker as a kit window. `rb.ui.kit.pick.open` opens a
-- `render = "nodes"` picker and the window that shows it, in one of the
-- layout presets (`rb.ui.kit.pick.presets`): the query line, the list and,
-- when the picker has a `preview`, the preview pane beside or under the
-- list, with a key that hides and shows it.
--
--   rb.ui.kit.pick.open({
--     preset = "default", title = "Fruit", items = items,
--     preview = function(item) return { kind = "text", text = item.detail } end,
--     on_select = function(item) end,
--   })
--
-- The matching, the query and the selection stay native, so a list of ten thousand items filters as fast as the
-- native box does. Enter chooses, Esc cancels, and either closes the
-- window with it.

local Win = require("rb.ui.kit.win")
local text = require("rb.ui.kit.text")
local styles = require("rb.ui.kit.styles")
local presets = require("rb.ui.kit.pick.presets")

---@class rb.ui.PickOpts
---@field id? string The picker's id: the `picker.row` hook's key, and the name `rb.opt.ui.picker.columns` and `.preset` know it by.
---@field preset? string A preset of `rb.ui.kit.pick.presets`. Default "default", or `rb.opt.ui.picker.preset[id]` for a named picker.
---@field title? string The window's title.
---@field items table[]|fun(query: string): table[] As `rb.ui.picker.open`.
---@field preview? fun(item: table): table A node for the highlighted item.
---@field preview_pos? "right"|"bottom"|"hidden" Where the pane goes, over the preset.
---@field toggle? string The key that hides and shows the preview. Default "<C-t>".
---@field on_select? fun(item: table, ctx: table): table? Gets the chosen item. May return a command result.
---@field on_tab? fun(item: table, ctx: table): table? Runs in place of `on_select` on Tab.
---@field on_cancel? fun(ctx: table): table? Called when the user cancels.
---@field on_highlight? fun(item: table, ctx: table) Runs when the highlighted item changes.
---@field selected? integer The item the highlight starts on, counted from 1.
---@field initial_query? string
---@field fuzzy? boolean
---@field match? "fuzzy"|"words" `"words"`: every whitespace-separated word of the query must be a case-insensitive substring of the label and detail, in any order. Not with `fuzzy = false`.
---@field keys? table<string, function|{ [1]: function, desc?: string }> Keys the picker takes itself while it holds the keyboard, in Lua key notation (`<C-d>`). The function gets the picker's ctx, whose `item` is the highlighted item. An entry with a `desc` is named in the footer.
---@field choose? string What Enter does, as the footer says it. Default "choose".
---@field cancel? string What Esc does, as the footer says it. Default "cancel".
---@field paste? boolean Whether a paste lands in the query. Default true.
---@field cancel_on_empty_backspace? boolean Backspace on an empty query cancels the picker instead of doing nothing. Default false.
---@field multi? boolean
---@field max_height? integer Rows the list caps at, 5 to 64. Default 12.
---@field footer? boolean Whether the window draws its key-hint footer. Default true.
---@field win? rb.ui.kit.WinOpts More fields for the window, over the preset.

-- `<C-d>` as the footer says it: `ctrl+d`.
local function key_label(notation)
  local inner = notation:match("^<(.+)>$")
  if not inner then
    return notation
  end
  inner = inner:gsub("^C%-", "ctrl+"):gsub("^M%-", "alt+"):gsub("^S%-", "shift+")
  return inner:lower()
end

---@class rb.ui.kit.Pick: rb.ui.kit.Win
---@field picker_id string The picker the window shows.
---@field preview_on boolean Whether the preview pane is shown.
local Pick = Win:extend("Pick")

---@param opts rb.ui.PickOpts?
function Pick:init(opts)
  opts = opts or {}
  -- A named picker takes its layout from its option entry when the caller
  -- named no preset.
  local preset_name = opts.preset
  if preset_name == nil and opts.id ~= nil then
    local by_id = rb.ui.surface.opt("picker", "preset", {})
    if type(by_id) == "table" then
      preset_name = by_id[opts.id]
    end
  end
  local preset = presets.resolve(preset_name)
  local pos = opts.preview_pos or preset.preview or "right"
  self.preview_at = pos == "hidden" and "right" or pos
  self.preview_on = opts.preview ~= nil and pos ~= "hidden"
  self.toggle_key = opts.toggle or "<C-t>"
  self.closed = false

  -- The key that hides and shows the preview runs through the picker's own
  -- `keys`: while the picker is open no window key can fire.
  local picker_keys = {}
  local key_hints = {}
  local named = {}
  for notation in pairs(opts.keys or {}) do
    named[#named + 1] = notation
  end
  table.sort(named)
  for _, notation in ipairs(named) do
    local entry = opts.keys[notation]
    local fn, desc = entry, nil
    if type(entry) == "table" then
      fn, desc = entry[1], entry.desc
    end
    if type(fn) ~= "function" then
      error("rb.ui.kit.pick.open: keys[" .. notation .. "] must be a function", 3)
    end
    picker_keys[notation] = fn
    if desc then
      key_hints[#key_hints + 1] = { notation, desc }
    end
  end
  if opts.preview then
    picker_keys[self.toggle_key] = function()
      self:toggle_preview()
    end
  end

  -- Enter, Tab and Esc close the window with the picker, whichever of the
  -- two the key ended.
  local function finish(fn, a, b)
    if self.closed then
      return nil
    end
    self.closed = true
    self:unmount()
    if fn then
      return fn(a, b)
    end
    return nil
  end

  self.picker_id = rb.ui.picker.open({
    id = opts.id,
    title = opts.title or "",
    items = opts.items,
    selected = opts.selected,
    initial_query = opts.initial_query,
    fuzzy = opts.fuzzy,
    match = opts.match,
    paste = opts.paste,
    multi = opts.multi,
    max_height = opts.max_height,
    preview = opts.preview,
    render = "nodes",
    keys = picker_keys,
    on_highlight = opts.on_highlight,
    on_query = opts.on_query,
    cancel_on_empty_backspace = opts.cancel_on_empty_backspace,
    on_select = function(item, ctx)
      return finish(opts.on_select, item, ctx)
    end,
    on_tab = opts.on_tab
        and function(item, ctx)
          return finish(opts.on_tab, item, ctx)
        end
      or nil,
    on_cancel = function(ctx)
      return finish(opts.on_cancel, ctx)
    end,
  })

  -- Everything from here builds the window's spec. A failure (or a Lua
  -- deadline) must not leave the picker above parked with no window: its
  -- id would refuse every later open.
  local built, err = pcall(function()
    local footer = text.line()
    if opts.footer ~= false then
      footer:append("enter", "ui.key")
      footer:append(" " .. (opts.choose or "choose") .. "  ", "ui.key.desc")
      if opts.on_tab then
        footer:append("tab", "ui.key")
        footer:append(" more  ", "ui.key.desc")
      end
      footer:append("↑↓", "ui.key")
      footer:append(" move  ", "ui.key.desc")
      for _, hint in ipairs(key_hints) do
        footer:append(key_label(hint[1]), "ui.key")
        footer:append(" " .. hint[2] .. "  ", "ui.key.desc")
      end
      if opts.preview then
        footer:append(self.toggle_key, "ui.key")
        footer:append(" preview  ", "ui.key.desc")
      end
      footer:append("esc", "ui.key")
      footer:append(" " .. (opts.cancel or "cancel"), "ui.key.desc")
    end

    local spec = {
      title = opts.title,
      footer = footer,
      default_keys = false,
      -- A net for the case the picker ended without a choice (a
      -- `rb.ui.picker.close`): the window still closes on a key.
      keys = { q = "close", ["<Esc>"] = "close" },
      zindex = styles.zindex(),
      redraw = "manual",
      render = function()
        return self:_nodes()
      end,
    }
    for key, value in pairs(preset) do
      if key ~= "preview" then
        spec[key] = value
      end
    end
    for key, value in pairs(opts.win or {}) do
      -- The picker nodes are the window's content; a caller's `render` or
      -- `child` would leave the picker unseen.
      if key ~= "render" and key ~= "child" then
        spec[key] = value
      end
    end
    Pick.super.init(self, spec)
  end)
  if not built then
    pcall(rb.ui.picker.close, self.picker_id)
    error(err, 0)
  end
end

---Open the window. When it cannot open, the picker opened for it closes,
---so no id stays parked with no window to show it.
---@return rb.ui.kit.Pick
function Pick:mount()
  if self.id then
    return self
  end
  local ok, result = pcall(Pick.super.mount, self)
  if not ok then
    if not self.closed then
      self.closed = true
      pcall(rb.ui.picker.close, self.picker_id)
    end
    error(result, 0)
  end
  return result
end

---The node tree: the query over the list, with the preview pane where the
---preset puts it.
function Pick:_nodes()
  local query = { kind = "picker_query", picker = self.picker_id }
  local list = { kind = "picker_list", picker = self.picker_id }
  if self.preview_on and self.preview_at == "right" then
    return {
      kind = "hstack",
      gap = 1,
      constraints = { "percent:45", "percent:55" },
      children = {
        {
          kind = "vstack",
          gap = 1,
          constraints = { "fixed:1", "grow:1" },
          children = { query, list },
        },
        { kind = "picker_preview", picker = self.picker_id },
      },
    }
  end
  local children, constraints = { query, list }, { "fixed:1", "grow:1" }
  if self.preview_on then
    children[#children + 1] = { kind = "picker_preview", picker = self.picker_id }
    constraints = { "fixed:1", "percent:60", "percent:40" }
  end
  return { kind = "vstack", gap = 1, constraints = constraints, children = children }
end

---Hide the preview pane, or show it again where the preset puts it.
function Pick:toggle_preview()
  self.preview_on = not self.preview_on
  self:redraw()
end

---Open a picker in a kit window, in one of the layout presets. Returns the
---window.
---@param opts rb.ui.PickOpts?
---@return rb.ui.kit.Pick
function Pick.open(opts)
  if opts ~= nil and type(opts) ~= "table" then
    error("rb.ui.kit.pick.open: opts must be a table", 2)
  end
  return Pick.new(opts):mount()
end

-- The layout presets, as `rb.ui.kit.pick.presets`.
Pick.presets = presets

return Pick
