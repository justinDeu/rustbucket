-- The keys of kit windows: the default keys table, the kit actions it names,
-- and the footer that lists them.
--
-- A key spec is what `rb.ui.win.open` takes in `keys`, plus kit action names:
--
--   keys = {
--     q = "close",                                  -- kit action (the host's own here)
--     ["<C-d>"] = { "scroll_half_down", desc = "half page" },
--     gg = { function(ctx) list:first() end, desc = "top" },
--     ["<Esc>"] = false,                            -- drop a default
--   }
--
-- Kit actions run on the window's component tree: the focused component
-- first, then the ones that hold it. A default key whose action nothing in
-- the window handles is left out, so a scroll view gets no `submit` key.

local M = {}

---The kit actions and what each does, for help and the footer.
M.actions = {
  close = "close the window",
  cancel = "cancel and close",
  submit = "choose the item",
  next = "next item or line",
  prev = "previous item or line",
  first = "go to the top",
  last = "go to the bottom",
  page_down = "page down",
  page_up = "page up",
  scroll_down = "scroll down a line",
  scroll_up = "scroll up a line",
  scroll_half_down = "half a page down",
  scroll_half_up = "half a page up",
  focus_next = "focus the next box",
  focus_prev = "focus the previous box",
  tab_next = "next tab",
  tab_prev = "previous tab",
  toggle_mark = "mark or unmark the item",
  toggle_help = "show or hide the keys",
  expand = "open the node",
  collapse = "close the node or go to its parent",
  toggle = "open or close the node",
}
for i = 1, 9 do
  M.actions["tab_" .. i] = "tab " .. i
end

---The keys every kit window starts from. Patch it in `init.lua`
---(`rb.ui.kit.defaults.keys.x = "close"`), or drop one with `false`.
---A `desc` puts the key in the window's footer; keys with the same `desc`
---share one entry (`j/k`).
---@type table<string, any>
M.defaults = {
  q = { "close", desc = "close" },
  j = { "next", desc = "move" },
  k = { "prev", desc = "move" },
  ["<Down>"] = "next",
  ["<Up>"] = "prev",
  ["<C-n>"] = "next",
  ["<C-p>"] = "prev",
  gg = { "first", desc = "top/bottom" },
  G = { "last", desc = "top/bottom" },
  ["<Home>"] = "first",
  ["<End>"] = "last",
  ["<PageDown>"] = "page_down",
  ["<PageUp>"] = "page_up",
  ["<C-f>"] = "page_down",
  ["<C-b>"] = "page_up",
  ["<C-d>"] = "scroll_half_down",
  ["<C-u>"] = "scroll_half_up",
  ["<C-e>"] = "scroll_down",
  ["<C-y>"] = "scroll_up",
  ["<CR>"] = { "submit", desc = "open" },
  ["<Space>"] = "toggle_mark",
  ["<Tab>"] = { "tab_next", desc = "tabs" },
  ["<S-Tab>"] = { "tab_prev", desc = "tabs" },
  l = "tab_next",
  h = "tab_prev",
  ["<C-w>w"] = "focus_next",
  ["<C-w>W"] = "focus_prev",
  ["?"] = { "toggle_help", desc = "keys" },
}
for i = 1, 9 do
  M.defaults[tostring(i)] = "tab_" .. i
end

-- The order keys show in a footer: movement first, then the window's own
-- keys, help and closing last.
local ORDER = { "j", "k", "gg", "G", "<Tab>", "<S-Tab>", "<CR>" }
local LAST = { ["?"] = 1001, q = 1002, ["<Esc>"] = 1003 }

local function spec_parts(spec)
  if type(spec) == "table" then
    return spec[1], spec.desc
  end
  return spec, nil
end

---The keys of a window: `base` (the defaults), then `component` keys, then
---`own`, each later one winning a key. `false` drops a key. Returns the merged
---table, in the shape the window keeps until it turns it into host keys.
---@param ... table<string, any>?
---@return table<string, any>
function M.merge(...)
  local out = {}
  for i = 1, select("#", ...) do
    local keys = select(i, ...)
    if type(keys) == "table" then
      for key, spec in pairs(keys) do
        out[key] = spec
      end
    end
  end
  return out
end

---The keys table `rb.ui.win.open` takes, from a kit keys table. `run(name,
---ctx)` runs a kit action and returns its command result, if any. A host
---action string (`"close"`, or a name of `rb.ui.action`) stays as it is.
---`handles(name)` says whether the window has a component for a kit action:
---a default key without one is left out.
---@param keys table<string, any>
---@param run fun(name: string, ctx: table): table?
---@param handles fun(name: string): boolean
---@param explicit table<string, boolean>? Keys the caller set, kept whatever `handles` says.
---@return table<string, any>
function M.host_keys(keys, run, handles, explicit)
  local out = {}
  for key, spec in pairs(keys) do
    if spec == false then
      if explicit and explicit[key] then
        out[key] = false
      end
    else
      local action, desc = spec_parts(spec)
      local value
      if type(action) == "function" then
        value = action
      elseif action == "close" then
        value = "close"
      elseif type(action) == "string" and M.actions[action] then
        if handles(action) or (explicit and explicit[key]) then
          local name = action
          value = function(ctx)
            return run(name, ctx)
          end
        end
      elseif type(action) == "string" then
        value = action
      end
      if value ~= nil then
        out[key] = desc and { value, desc = desc } or value
      end
    end
  end
  return out
end

---The keys of `keys` (host keys or kit keys) that have a `desc`, grouped by
---it: `{ { key = "j/k", desc = "move" }, ... }`, keys that share a desc
---joined by `/`, in a steady order (movement first, help and close last).
---@param keys table<string, any>
---@return { key: string, desc: string }[]
function M.groups(keys)
  local groups, order = {}, {}
  local rank = {}
  for i, key in ipairs(ORDER) do
    rank[key] = i
  end
  for key, r in pairs(LAST) do
    rank[key] = r
  end
  local names = {}
  for key, spec in pairs(keys) do
    local _, desc = spec_parts(spec)
    if desc then
      names[#names + 1] = key
    end
  end
  table.sort(names, function(a, b)
    local ra, rb = rank[a] or 100, rank[b] or 100
    if ra ~= rb then
      return ra < rb
    end
    return a < b
  end)
  for _, key in ipairs(names) do
    local _, desc = spec_parts(keys[key])
    if not groups[desc] then
      groups[desc] = {}
      order[#order + 1] = desc
    end
    table.insert(groups[desc], M.label(key))
  end
  local out = {}
  for i, desc in ipairs(order) do
    out[i] = { key = table.concat(groups[desc], "/"), desc = desc }
  end
  return out
end

---The footer line for `keys` (host keys or kit keys): the `groups` as
---`key desc` pairs.
---@param keys table<string, any>
---@return rb.ui.kit.Line?
function M.footer(keys)
  local text = require("rb.ui.kit.text")
  local groups = M.groups(keys)
  if #groups == 0 then
    return nil
  end
  local line = text.line()
  for i, group in ipairs(groups) do
    if i > 1 then
      line:append("  ", "ui.footer")
    end
    line:append(group.key, "ui.key")
    line:append(" " .. group.desc, "ui.key.desc")
  end
  return line
end

local LABELS = {
  ["<CR>"] = "enter",
  ["<Esc>"] = "esc",
  ["<Tab>"] = "tab",
  ["<S-Tab>"] = "S-tab",
  ["<Space>"] = "space",
  ["<Up>"] = "↑",
  ["<Down>"] = "↓",
  ["<Left>"] = "←",
  ["<Right>"] = "→",
  ["<PageUp>"] = "pgup",
  ["<PageDown>"] = "pgdn",
  ["<Home>"] = "home",
  ["<End>"] = "end",
}

---How a key reads in a footer: `<CR>` is `enter`, `<C-d>` is `C-d`.
---@param key string
---@return string
function M.label(key)
  if LABELS[key] then
    return LABELS[key]
  end
  return (key:gsub("^<(.-)>$", "%1"))
end

return M
