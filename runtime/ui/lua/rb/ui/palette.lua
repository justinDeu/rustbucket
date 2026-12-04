-- The command palette (ctrl-p) and /help: the commands the registry holds,
-- as pickers. Both read the registry when they open, so a command a plugin
-- or the daemon registered is there.
--
-- Commands are listed under the heading of their `group`, a field of the
-- command spec (`group = "Session"`). A command with no group falls back to
-- the table below when it is one of the daemon's, then to its source: skills
-- go under "Skills" and anything else under "Other".

local M = {}

-- The headings, in the order they are listed. A group of no command is not
-- shown. A group not named here follows these, alphabetically.
M.GROUPS = {
  "Session",
  "Model & mode",
  "Agents",
  "View",
  "Config & health",
  "Tools",
  "Skills",
  "Other",
}

-- The group of a command that sets none: the daemon's own commands, which
-- are not registered from Lua.
M.FALLBACK = {
  compact = "Session",
  format = "Tools",
}

function M.group_of(c)
  if c.group and c.group ~= "" then return c.group end
  if M.FALLBACK[c.name] then return M.FALLBACK[c.name] end
  if c.source == "skill" then return "Skills" end
  return "Other"
end

local function group_rank(group)
  for i, name in ipairs(M.GROUPS) do
    if name == group then return i end
  end
  return #M.GROUPS + 1
end

-- Key strings by slash command, from the keymap: `ctrl-p` style rows for a
-- binding of `<key>` to `/name`.
local function command_keys()
  local keys = {}
  for _, row in ipairs(rb.ui.keymap.list()) do
    if row.mode == "insert" and not row.context and type(row.action) == "string" then
      local name = row.action:match("^/(%S+)")
      if name and not keys[name] then
        keys[name] = row.key
      end
    end
  end
  return keys
end

local function connected(state)
  local daemon = type(state) == "table" and state.daemon or nil
  local link = type(daemon) == "table" and daemon.connection or nil
  if type(link) ~= "table" or link.phase == nil then return true end
  return link.phase == "connected"
end

-- The commands to list, in group order and by name inside a group. A command
-- that only makes sense while the link is down (`offline_only`) is left out
-- while it is up.
function M.commands(state)
  local up = connected(state)
  local out = {}
  for _, c in ipairs(rb.ui.command.list()) do
    if up == false or not c.offline_only then
      c.group = M.group_of(c)
      out[#out + 1] = c
    end
  end
  table.sort(out, function(a, b)
    local ra, rb = group_rank(a.group), group_rank(b.group)
    if ra ~= rb then return ra < rb end
    if ra > #M.GROUPS and a.group ~= b.group then return a.group < b.group end
    return a.name < b.name
  end)
  return out
end

local function with_aliases(c)
  if #c.aliases == 0 then
    return c.description
  end
  local names = {}
  for _, alias in ipairs(c.aliases) do
    names[#names + 1] = "/" .. alias
  end
  return string.format("%s (also %s)", c.description, table.concat(names, ", "))
end

--- Run the command the user picked, as if it were typed.
local function run(item)
  return { kind = "ui_action", action = "/" .. item.value.name }
end

function M.open(ctx)
  local keys = command_keys()
  local items = {}
  for _, c in ipairs(M.commands(ctx and ctx.state)) do
    items[#items + 1] = {
      label = c.usage or ("/" .. c.name),
      detail = with_aliases(c),
      hint = keys[c.name],
      section = c.group,
      value = { name = c.name },
    }
  end
  rb.ui.kit.pick.open({
    title = "Commands",
    items = items,
    on_select = run,
    -- Tab accepts the suggestion: the command waits in the input for its
    -- arguments and for Enter.
    on_tab = function(item)
      rb.ui.input.set("/" .. item.value.name .. " ")
    end,
  })
end

-- What the help shows beside a command: the description in full, wrapped,
-- the aliases, and what each argument is.
local function describe(c, width)
  local lines = {}
  local function add(text, style)
    for _, row in ipairs(rb.ui.text.wrap_plain(text, width)) do
      lines[#lines + 1] = { kind = "text", text = row, style = style or "body" }
    end
  end
  add(c.usage or ("/" .. c.name), "command.key")
  lines[#lines + 1] = { kind = "spacer", height = 1 }
  add(c.description)
  if #c.aliases > 0 then
    lines[#lines + 1] = { kind = "spacer", height = 1 }
    local names = {}
    for i, alias in ipairs(c.aliases) do names[i] = "/" .. alias end
    add("also " .. table.concat(names, ", "), "body.dim")
  end
  for _, arg in ipairs(c.args or {}) do
    if arg.description then
      lines[#lines + 1] = { kind = "spacer", height = 1 }
      add(arg.name .. ": " .. arg.description, "body.dim")
    end
  end
  return { kind = "vstack", children = lines }
end

function M.help(ctx)
  local items = {}
  local by_name = {}
  for _, c in ipairs(M.commands(ctx and ctx.state)) do
    by_name[c.name] = c
    items[#items + 1] = {
      label = c.usage or ("/" .. c.name),
      detail = c.description,
      section = c.group,
      value = { name = c.name },
    }
  end
  -- The keys of the insert mode that say what they do.
  local rows = {}
  for _, row in ipairs(rb.ui.keymap.list()) do
    if row.mode == "insert" and not row.context and row.action and row.desc then
      rows[#rows + 1] = row
    end
  end
  table.sort(rows, function(a, b) return a.key < b.key end)
  for _, row in ipairs(rows) do
    items[#items + 1] = {
      label = row.desc,
      hint = row.key,
      section = "Keys",
      value = { key = row.key },
    }
  end
  rb.ui.kit.pick.open({
    title = "Help",
    items = items,
    preview = function(item)
      local c = item.value.name and by_name[item.value.name]
      if not c then
        return { kind = "text", text = item.value.key and ("key " .. item.value.key) or "", style = "body.dim" }
      end
      return describe(c, 44)
    end,
    on_select = function(item)
      -- Help only points: the command waits in the input for its arguments
      -- and for Enter. A key row only explains itself.
      if item.value.name then
        rb.ui.input.set("/" .. item.value.name .. " ")
      end
      return nil
    end,
  })
end

rb.ui.action.register("palette.open", M.open, { description = "Open the command palette" })
rb.ui.action.register("help.open", M.help, { description = "Show the commands and keys" })

-- The picker a typed or palette command opens when it needs an argument and
-- the line gave none: the values the argument completes to. The runtime calls
-- this with `command`, `arg`, `index`, `typed` (the words already typed) and
-- `values` (`{ value, description }`). Choosing one runs the command again.
rb.ui.action.register("command.arg_picker", function(ctx)
  local items = {}
  for i, v in ipairs(ctx.values or {}) do
    items[i] = { label = v.value, detail = v.description ~= "" and v.description or nil, value = v.value }
  end
  local line = "/" .. ctx.command
  for _, word in ipairs(ctx.typed or {}) do line = line .. " " .. word end
  rb.ui.picker.open({
    title = "/" .. ctx.command .. " <" .. ctx.arg .. ">",
    items = items,
    placement = "top",
    max_height = 12,
    presentation = { width = 56 },
    on_select = function(item)
      return { kind = "ui_action", action = line .. " " .. item.value }
    end,
  })
  return nil
end, { description = "Pick the value of a command's missing argument" })

return M
