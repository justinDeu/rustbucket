-- `/inspect`: the painted screen under a crosshair. The crosshair, its
-- guides and the cell report float are the runtime's own (Rust) overlay:
-- `/inspect` only turns it on, and Esc, `q` or Ctrl-C turns it off.
--
-- `/inspect surfaces` is this file's window: every surface the machinery
-- holds, its version, owner, groups, option defaults, hooks with their
-- stats, and the replacement that took it over — what a theme or a plugin
-- can claim, at a glance.

local M = {}

local function dim(text)
  return { text = text, style = "ui.inspect.dim" }
end

local function plain(text)
  return { text = text, style = "ui.inspect.text" }
end

local function marked(text)
  return { text = text, style = "ui.inspect.accent" }
end

local function titled(text)
  return { text = text, style = "ui.inspect.title" }
end

local function ms(us)
  if us >= 1000 then
    return (string.format("%.1fms", us / 1000):gsub("%.0ms$", "ms"))
  end
  return tostring(us) .. "µs"
end

-- One option value as a word: a function shows as its name, not its
-- answer; a table prints like `rb.inspect` (sorted keys, one line).
local function show_value(value)
  local kind = type(value)
  if kind == "function" then
    return "fn"
  elseif kind == "table" then
    return require("rb.util.tbl").inspect(value)
  elseif kind == "string" then
    return string.format("%q", value)
  end
  return tostring(value)
end

-- The option words, `key=value`. The defaults are the definition's own, or
-- for a shipped surface its option file's; a key the user changed shows
-- `default -> effective`.
local function option_words(spec)
  local defaults = {}
  for _, source in ipairs({ spec.file_option or {}, spec.option or {} }) do
    for key, value in pairs(type(source) == "table" and source or {}) do
      defaults[key] = value
    end
  end
  local effective = type(spec.effective_option) == "table" and spec.effective_option or {}
  local keys = {}
  for key in pairs(defaults) do
    keys[#keys + 1] = key
  end
  table.sort(keys)
  local words = {}
  for _, key in ipairs(keys) do
    local shown = show_value(defaults[key])
    if effective[key] ~= nil then
      local now = show_value(effective[key])
      if now ~= shown then
        shown = shown .. " -> " .. now
      end
    end
    words[#words + 1] = key .. "=" .. shown
  end
  return table.concat(words, " ")
end

-- The stats of one hook name, as spans: one row per registered entry.
local function hook_rows(rows, name)
  local out = {}
  for _, row in ipairs(rows) do
    if row.name == name then
      local head = string.format("  set %s", row.name)
      if row.key ~= "*" then
        head = head .. "[" .. row.key .. "]"
      end
      local stats = string.format(
        "v%s  %d calls  %s max  %d over  %s",
        tostring(row.version),
        row.calls or 0,
        ms(row.max_us or 0),
        row.over_budget or 0,
        row.owner)
      if row.disabled then
        stats = stats .. "  disabled"
      end
      out[#out + 1] = { plain(head), dim("  " .. stats) }
      if row.last_error then
        out[#out + 1] = { dim("    last error: " .. row.last_error) }
      end
    end
  end
  return out
end

---The rows of the view, so a panel or a test can read the same listing.
---@return table[]
function M.rows()
  local rows = {}
  local hooks = rb.ui.hook.list()
  local ids = rb.ui.surface.list()
  if #ids == 0 then
    rows[#rows + 1] = { dim("no surfaces are defined") }
    return rows
  end
  for _, id in ipairs(ids) do
    local spec = rb.ui.surface.get(id)
    if type(spec) == "table" then
      local head = {
        titled(id),
        dim("  v" .. tostring(spec.version) .. "  " .. tostring(spec.owner)),
      }
      if spec.replacement then
        head[#head + 1] = marked("  replaced by " .. spec.replacement)
      elseif spec.replace then
        head[#head + 1] = dim("  replaceable")
      end
      rows[#rows + 1] = head
      if #spec.groups > 0 then
        local groups = {}
        for _, part in ipairs(spec.groups) do
          groups[#groups + 1] = "ui." .. id .. "." .. part
        end
        rows[#rows + 1] = { dim("  groups  "), plain(table.concat(groups, " ")) }
      end
      local words = option_words(spec)
      if words ~= "" then
        rows[#rows + 1] = { dim("  option  "), plain("rb.opt.ui." .. id .. "  "), dim(words) }
      end
      local hooks_of = {}
      for hook_name, decl in pairs(spec.hooks or {}) do
        hooks_of[#hooks_of + 1] = hook_name
      end
      table.sort(hooks_of)
      for _, hook_name in ipairs(hooks_of) do
        local decl = spec.hooks[hook_name]
        local declared = "  hook " .. hook_name .. "  " .. decl.class
        if type(decl.keys) == "table" then
          declared = declared .. "  keys " .. table.concat(decl.keys, ",")
        end
        rows[#rows + 1] = { dim(declared) }
        for _, row in ipairs(hook_rows(hooks, id .. "." .. hook_name)) do
          rows[#rows + 1] = row
        end
      end
      rows[#rows + 1] = { dim("  source  " .. tostring(spec.source)) }
    end
  end
  return rows
end

local open_win

---Open the window, or bring the open one to the front.
function M.open_surfaces()
  local k = rb.ui.kit
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local scroll = k.Scroll.new({ rows = {} })
  local win = k.Win.new({
    name = "inspect",
    style = "dialog",
    title = "surfaces",
    child = scroll,
    keys = { j = "next", k = "prev", gg = "first", G = "last" },
    render = function()
      scroll:set_rows(M.rows())
      return scroll
    end,
  })
  win:on("close", function()
    if open_win == win then
      open_win = nil
    end
  end)
  open_win = win
  return win:mount()
end

-- `/inspect` puts the crosshair on screen; `/inspect surfaces` opens the
-- listing. The crosshair itself answers to the runtime, which records the
-- frame only while it runs.
rb.ui.command.register("inspect", {
  group       = "View",
  description = "Inspect the painted screen: a crosshair that names the paint under a cell",
  palette     = true,
  during_turn = "run",
  slash       = true,
  args        = { { name = "what", required = false } },
  run = function(ctx)
    local what = ctx.args[1]
    if what == nil or what == "" then
      return { kind = "ui_action", action = "inspect.begin" }
    end
    if what == "surfaces" then
      -- The window is the answer; returning it would hand the command
      -- runner a mounted view to serialize.
      M.open_surfaces()
      return nil
    end
    return {
      kind = "notice",
      command = "/inspect",
      status = "err",
      title = "Unknown /inspect argument",
      lines = { "`/inspect` puts the crosshair on screen; `/inspect surfaces` lists every surface." },
    }
  end,
})

return M
