-- Window presets: `rb.ui.kit.Win.new({ style = "dialog", ... })` starts from
-- one of these. A preset is a table of `rb.ui.win.open` fields; the window's
-- own fields win. Add your own (`rb.ui.kit.styles.presets.wide = { ... }`) or
-- change a shipped one in `init.lua`.
--
-- The presets leave `border`, `title_pos`, `footer_pos` and `padding` to
-- `rb.opt.ui.kit` unless the shape needs them (a split's horizontal border).

local M = {}

---@type table<string, table>
M.presets = {
  -- A large window over the screen: /health.
  float = {
    width = "80%",
    height = "80%",
    min_width = 40,
    min_height = 10,
    footer = "keys",
    backdrop = 35,
  },
  -- A box sized to its content, centered: /status, confirmations.
  dialog = {
    width = 76,
    max_width = "90%",
    height = "fit",
    max_height = "85%",
    footer = "keys",
    backdrop = 35,
  },
  -- A list of keys or a short text that closes on any key you would expect.
  help = {
    width = 64,
    max_width = "90%",
    height = "fit",
    max_height = "80%",
    footer = "keys",
  },
  -- A docked bottom pane that pushes the layout up: a live log.
  split = {
    dock = "bottom",
    height = "30%",
    border = "horizontal",
    padding = { 0, 1 },
    enter = false,
  },
  -- A docked side pane.
  sidebar = {
    dock = "right",
    width = 42,
    border = "none",
    padding = { 0, 1 },
    enter = false,
  },
  -- A menu under the input cursor.
  dropdown = {
    relative = "cursor",
    anchor = "NW",
    at = "SW",
    width = "fit",
    max_width = 60,
    height = "fit",
    max_height = 12,
    padding = 0,
  },
  -- A message at the top right that takes no keys.
  notification = {
    anchor = "NE",
    row = 1,
    col = -2,
    width = 48,
    height = "fit",
    max_height = 10,
    focusable = false,
    zindex = 200,
  },
}

---The defaults `rb.opt.ui.kit` stands for.
M.defaults = {
  border = "rounded",
  title_pos = "left",
  footer_pos = "right",
  padding = { 0, 1 },
  backdrop = nil,
}

local PRESENTATION = { "border", "title_pos", "footer_pos", "padding", "backdrop" }

local function copy(value)
  if type(value) ~= "table" then
    return value
  end
  -- Option lists (padding, border characters) are proxies: read them by
  -- index, which their metatable serves.
  local out = {}
  for i = 1, #value do
    out[i] = value[i]
  end
  for k, v in pairs(value) do
    out[k] = v
  end
  return out
end

---The presentation every kit window starts from: `M.defaults`, then
---`rb.opt.ui.kit`.
---@return table
function M.config()
  local out = {}
  for _, key in ipairs(PRESENTATION) do
    out[key] = copy(M.defaults[key])
  end
  -- `rb.opt.ui.kit` is a proxy (a userdata); a list in it reads as a table
  -- and an unset field as the null sentinel (a userdata too), which leaves
  -- the default. No pcall: a failed one counts against the frame in the UI
  -- coverage.
  local opt = rb.opt.ui.kit
  if opt ~= nil then
    for _, key in ipairs(PRESENTATION) do
      local value = opt[key]
      local kind = type(value)
      if kind == "string" or kind == "number" or kind == "boolean" or kind == "table" then
        out[key] = copy(value)
      end
    end
  end
  return out
end

---The fields of preset `name` under the presentation of `rb.opt.ui.kit`.
---An unknown name is an error that lists the presets.
---@param name string?
---@return table
function M.resolve(name)
  local out = M.config()
  if name == nil then
    return out
  end
  local preset = M.presets[name]
  if not preset then
    local names = {}
    for key in pairs(M.presets) do
      names[#names + 1] = key
    end
    table.sort(names)
    error(("rb.ui.kit: no window style %q (the styles are %s)"):format(name, table.concat(names, ", ")), 3)
  end
  for key, value in pairs(preset) do
    -- A preset backdrop yields to a backdrop the user chose.
    if not (key == "backdrop" and out.backdrop ~= nil) then
      out[key] = copy(value)
    end
  end
  return out
end

---The `zindex` above every open window under the notifications (200): for
---a window that must show over the others. `rb.ui.kit.zindex()`.
---@return integer
function M.zindex()
  local top = 49
  for _, info in ipairs(rb.ui.win.list()) do
    if info.z > top and info.z < 200 then
      top = info.z
    end
  end
  return math.min(199, top + 1)
end

return M
