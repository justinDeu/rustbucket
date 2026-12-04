-- Select: what `rb.ui.select(items, opts, on_choice)` does, as Neovim's
-- `vim.ui.select`. A short list opens a Menu in a dialog, its first nine
-- items on `1` to `9`. A long one opens the native picker, which filters as
-- you type (matching stays in Rust).
--
--   rb.ui.select({ "tabs", "spaces" }, { prompt = "Indent with" }, function(choice, index)
--     if choice then set_indent(choice) end
--   end)
--
-- Replace `rb.ui.select` in `init.lua` to choose your way everywhere, or
-- patch `rb.ui.kit.Select.open`. `Select.menu_max` is the longest list that
-- gets a Menu (default 12).

local M = {}

---The longest list that opens a Menu. Longer ones open the picker.
M.menu_max = 12

---@class rb.ui.SelectOpts
---@field prompt? string The window's title.
---@field format_item? fun(item: any): string|rb.ui.kit.ListItem The text of an item: a string, or a list item (`text`, `detail`, `hint`, `icon`). Default: a string item as it is, else its `text`, `label` or `name`, else `tostring`.
---@field kind? string What is chosen, for a replacement to tell lists apart. The shipped one ignores it.
---@field picker? boolean `true` always opens the picker, `false` always a Menu.
---@field selected? integer The item the cursor starts on.

-- The list item for `item`.
local function format(item, opts)
  local out = opts.format_item and opts.format_item(item) or nil
  if out == nil then
    if type(item) == "table" then
      out = item.text or item.label or item.name or tostring(item)
    else
      out = tostring(item)
    end
  end
  if type(out) == "table" then
    return {
      text = tostring(out.text or out.label or ""),
      detail = out.detail,
      hint = out.hint,
      icon = out.icon,
    }
  end
  return { text = tostring(out) }
end

local function check(items, opts, on_choice)
  if type(items) ~= "table" then
    error("rb.ui.select: items must be a list", 3)
  end
  if opts ~= nil and type(opts) ~= "table" then
    error("rb.ui.select: opts must be a table", 3)
  end
  if type(on_choice) ~= "function" then
    error("rb.ui.select: on_choice must be a function", 3)
  end
end

-- The picker: the item's index rides in `value`.
local function open_picker(items, opts, on_choice)
  local entries = {}
  for i, item in ipairs(items) do
    local f = format(item, opts)
    entries[i] = { label = f.text, detail = f.detail, hint = f.hint, icon = f.icon, value = i }
  end
  return rb.ui.picker.open({
    title = opts.prompt or "Select",
    items = entries,
    selected = opts.selected,
    on_select = function(entry, ctx)
      return on_choice(items[entry.value], entry.value, ctx)
    end,
    on_cancel = function(ctx)
      on_choice(nil, nil, ctx)
    end,
  })
end

-- A Menu in a dialog.
local function open_menu(items, opts, on_choice)
  local kit = require("rb.ui.kit")
  local text = require("rb.ui.kit.text")
  local entries = {}
  local widest = text.width(opts.prompt or "") + 4
  for i, item in ipairs(items) do
    local f = format(item, opts)
    f.id = i
    f.value = i
    if i <= 9 then
      f.key = tostring(i)
      f.hint = f.hint or tostring(i)
    end
    entries[i] = f
    local w = text.width(f.text) + (f.detail and text.width(f.detail) + 2 or 0) + (f.icon and text.width(f.icon) + 1 or 0)
    widest = math.max(widest, w + 8)
  end
  local menu = kit.Menu.new({ items = entries, selected = opts.selected, empty = "nothing to choose" })
  local chosen = false
  local win = kit.Win.new({
    style = "dialog",
    title = opts.prompt,
    -- Wide enough for the footer: j/k move  enter choose  ? keys  q close.
    width = math.max(44, math.min(76, widest + 4)),
    child = menu,
    zindex = kit.zindex(),
    redraw = "manual",
    keys = {
      ["<CR>"] = { "submit", desc = "choose" },
      -- In the help screen, not the footer.
      gg = "first",
      G = "last",
    },
  })
  menu:on("submit", function(_, entry, ctx)
    chosen = true
    win:unmount()
    local result = on_choice(items[entry.value], entry.value, ctx)
    return type(result) == "table" and result or false
  end)
  win:on("close", function(_, ctx)
    if not chosen then
      on_choice(nil, nil, ctx)
    end
  end)
  return win:mount()
end

---Ask for one of `items`. `on_choice(item, index, ctx)` gets the item and
---its index, or `nil, nil` when the user cancelled. What it returns for a
---choice is a command result (`ctx.ipc.request(...)`). Returns the window
---or the picker's id.
---@param items any[]
---@param opts rb.ui.SelectOpts?
---@param on_choice fun(item: any?, index: integer?, ctx: table): table?
---@return rb.ui.kit.Win|string
function M.open(items, opts, on_choice)
  check(items, opts, on_choice)
  opts = opts or {}
  local picker = opts.picker
  if picker == nil then
    picker = #items > M.menu_max
  end
  if picker then
    return open_picker(items, opts, on_choice)
  end
  return open_menu(items, opts, on_choice)
end

return M
