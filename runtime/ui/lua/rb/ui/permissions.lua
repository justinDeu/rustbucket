-- /permissions (and /allows): every rule in effect for the session on screen,
-- where each came from, which ones another rule makes redundant, and two
-- actions: prune a card answer, and print the Lua line that writes a rule in
-- init.lua. The daemon half is the runtime's `permissions` component
-- (`rb.rpc.register("rules")` and `("prune")`). Nothing here writes a file.

local M = {}

local SOURCE = {
  user = "user",
  project = "project",
  project_local = "project-local",
  mode = "mode",
  state = "state",
  session = "session",
  legacy = "legacy",
}

-- The marks a row carries: covered by a broader rule, beaten by a deny.
local function marks(row)
  if row.shadowed_by then
    return "shadowed by " .. tostring(row.shadowed_by)
  elseif row.covered_by then
    return "covered by " .. tostring(row.covered_by)
  end
  return nil
end

-- One picker item per rule, in the order the rules decide.
function M.items(view)
  local items = {}
  for _, row in ipairs((type(view) == "table" and view.rules) or {}) do
    -- The mark first: the origin is long and the picker cuts the detail.
    local detail = tostring(row.origin or SOURCE[row.source] or "")
    local mark = marks(row)
    if mark then
      detail = mark .. " · " .. detail
    end
    items[#items + 1] = {
      label = string.format("%-5s %s", tostring(row.effect), tostring(row.summary)),
      detail = detail,
      value = row,
    }
  end
  return items
end

-- The lines the preview and the rule's own view show.
function M.lines(row)
  local lines = {
    { tostring(row.effect) .. " " .. tostring(row.summary), "body.em" },
    { "id: " .. tostring(row.id), "body.dim" },
    { "from: " .. tostring(row.origin), "body" },
  }
  if row.reason and row.reason ~= "" then
    lines[#lines + 1] = { "reason: " .. tostring(row.reason), "body" }
  end
  if row.shadowed_by then
    lines[#lines + 1] = { "shadowed: " .. tostring(row.shadowed_by) .. " beats it wherever it matches", "status.warn" }
  elseif row.covered_by then
    lines[#lines + 1] = { "covered: " .. tostring(row.covered_by) .. " already does what it does", "status.warn" }
  end
  if row.lua then
    lines[#lines + 1] = { "lua: " .. tostring(row.lua), "body.dim" }
  end
  lines[#lines + 1] = {
    row.prunable and "enter: print Lua or prune" or "enter: print Lua (edit the file to change it)",
    "body.dim",
  }
  return lines
end

local function node(lines)
  local children = {}
  for _, line in ipairs(lines) do
    children[#children + 1] = { kind = "line", spans = { { text = line[1], style = line[2] } } }
  end
  return { kind = "vstack", children = children }
end

-- The exact line to paste into init.lua, in a window the user can copy from.
function M.print_lua(row)
  if not row.lua then
    rb.ui.notify({ text = "/permissions: this rule has no Lua form", level = "warn" })
    return
  end
  local kit = rb.ui.kit
  return kit.Win.new({
    name = "permissions.lua",
    style = "dialog",
    title = "Paste into init.lua",
    redraw = "manual",
    keys = {
      y = {
        function(ctx)
          rb.ui.clipboard.copy(row.lua)
          rb.ui.notify({ text = "copied the Lua line" })
          ctx.close()
        end,
        desc = "copy",
      },
    },
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 70
      local lines = kit.text.wrap({ { text = row.lua, style = "ui.kv.value" } }, width)
      lines[#lines + 1] = kit.text.line("")
      lines[#lines + 1] = kit.text.line({ { text = "Nothing is written: the file is yours.", style = "ui.muted" } })
      return kit.text.stack(lines)
    end,
  }):mount()
end

function M.prune(row)
  rb.ui.request("permissions", "prune", { id = row.id }, {
    on_reply = function(reply, err)
      if err then
        rb.ui.notify({ text = "/permissions: " .. tostring(err), level = "error" })
        return
      end
      local pruned = type(reply) == "table" and reply.pruned
      rb.ui.notify({
        text = pruned and ("pruned " .. tostring(row.id)) or (tostring(row.id) .. " was already gone"),
      })
      M.open()
    end,
  })
end

-- What can be done with one rule.
function M.actions(row)
  local items = { { label = "Print Lua", detail = "the line that writes this rule in init.lua", value = "lua" } }
  if row.prunable then
    items[#items + 1] = { label = "Prune", detail = "drop this card answer", value = "prune" }
  end
  rb.ui.picker.open({
    title = tostring(row.effect) .. " " .. tostring(row.summary),
    items = items,
    fuzzy = false,
    on_select = function(item)
      if item.value == "prune" then
        M.prune(row)
      else
        M.print_lua(row)
      end
    end,
  })
end

function M.show(view)
  local title = "Permissions: mode " .. tostring(view.mode) .. ", default " .. tostring(view.default)
  local items = M.items(view)
  if #items == 0 then
    rb.ui.notify({ text = title .. "; no rules" })
    return
  end
  rb.ui.picker.open({
    title = title,
    items = items,
    preview = function(item)
      return node(M.lines(item.value))
    end,
    on_select = function(item)
      M.actions(item.value)
    end,
  })
end

-- Ask the session for its rules and show them.
function M.open()
  rb.ui.request("permissions", "rules", {}, {
    on_reply = function(reply, err)
      if err then
        rb.ui.notify({ text = "/permissions: " .. tostring(err), level = "error" })
      elseif type(reply) ~= "table" then
        rb.ui.notify({ text = "/permissions: no answer", level = "error" })
      else
        M.show(reply)
      end
    end,
  })
end

return M
