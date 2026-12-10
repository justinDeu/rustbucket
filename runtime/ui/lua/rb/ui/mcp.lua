-- MCP servers: the /mcp command, the status line note for a server that
-- needs the user, and the card of an @server:uri resource mention.

local ACTIONS = { "reconnect", "enable", "disable", "approve", "login", "logout", "callback" }

local function servers_of(state)
  local mcp = type(state) == "table" and state.mcp or nil
  return (type(mcp) == "table" and type(mcp.servers) == "table") and mcp.servers or {}
end

local STATE_LOOK = {
  ready          = { "✓", "ready", "ui.ok" },
  pending        = { "●", "waiting", "ui.warn" },
  connecting     = { "●", "connecting", "ui.warn" },
  needs_approval = { "?", "needs approval", "ui.warn" },
  needs_auth     = { "?", "needs sign-in", "ui.warn" },
  failed         = { "✗", "failed", "ui.err" },
  disabled       = { "⊘", "off", "ui.muted" },
}

-- Collapse whitespace so a multi-line value takes one row.
local function one_line(text)
  return (tostring(text or ""):gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
end

local function act(action, status)
  return function(row, wctx)
    if not row then
      return nil
    end
    local server = row.server
    local verb = status or action
    rb.ui.notify({ text = verb .. " " .. tostring(server.name) .. "…" })
    return wctx.ipc.request("McpServerAction", {
      session_id = wctx.session_id,
      server     = server.name,
      action     = action,
    })
  end
end

local function toggle(row, wctx)
  if row and row.server.state == "disabled" then
    return act("enable", "turning on")(row, wctx)
  end
  return act("disable", "turning off")(row, wctx)
end

local M = {}

---The rows of the table: one per server, in the daemon's order.
---@param state table
---@return table[]
function M.rows(state)
  local rows = {}
  for _, server in ipairs(servers_of(state)) do
    local look = STATE_LOOK[server.state] or { "?", tostring(server.state), "ui.muted" }
    local tools = #(server.tools or {})
    rows[#rows + 1] = {
      id = server.name,
      glyph = look[1],
      name = tostring(server.name),
      state = look[2],
      tools = tools == 0 and "" or (tools == 1 and "1 tool" or (tools .. " tools")),
      where = tostring(server.scope or "") .. " " .. tostring(server.transport or ""),
      tone = look[3],
      server = server,
    }
  end
  return rows
end

---The details of a server, as key and value lines `width` wide.
---@param server table
---@param width integer
---@return rb.ui.kit.Line[]
function M.detail(server, width)
  local fields = {
    { server.transport == "stdio" and "command" or "url", tostring(server.target or "") },
  }
  if server.source then
    fields[#fields + 1] = { "from", tostring(server.source) }
  end
  if server.env_names and #server.env_names > 0 then
    fields[#fields + 1] = { "sets", table.concat(server.env_names, ", ") }
  end
  local offers = {}
  if server.tools and #server.tools > 0 then
    offers[#offers + 1] = #server.tools .. " tools"
  end
  if server.prompts and #server.prompts > 0 then
    local names = {}
    for _, prompt in ipairs(server.prompts) do
      names[#names + 1] = prompt.name
    end
    offers[#offers + 1] = "prompts " .. table.concat(names, " ")
  end
  if (server.resource_count or 0) > 0 then
    offers[#offers + 1] = server.resource_count .. " resources"
  end
  if server.protocol_version then
    offers[#offers + 1] = "protocol " .. tostring(server.protocol_version)
  end
  if #offers > 0 then
    fields[#fields + 1] = { "offers", table.concat(offers, " · ") }
  end
  if server.error then
    fields[#fields + 1] = { "error", one_line(server.error), style = "ui.err" }
  end
  for _, warning in ipairs(server.warnings or {}) do
    fields[#fields + 1] = { "note", tostring(warning), style = "ui.warn" }
  end
  return rb.ui.kit.text.kv_lines(fields, { width = width, key_width = 8 })
end

---The line over the table: how many servers are up.
---@param rows table[]
---@return rb.ui.kit.Line
function M.summary(rows)
  local text = rb.ui.kit.text
  local line = text.line()
  if #rows == 0 then
    return line
  end
  local ready, failed = 0, 0
  for _, row in ipairs(rows) do
    if row.server.state == "ready" then
      ready = ready + 1
    elseif row.server.state == "failed" then
      failed = failed + 1
    end
  end
  line:append(string.format("%d of %d up", ready, #rows), ready == #rows and "ui.ok" or "ui.muted")
  if failed > 0 then
    local badge = text.badge(failed .. " failed", "err")
    line:append("  ")
    line:append(badge.text, badge.style)
  end
  return line
end

-- The config files the daemon could not read: the first three.
local function problem_lines(state, width)
  local mcp = type(state) == "table" and state.mcp or nil
  local problems = type(mcp) == "table" and mcp.problems or {}
  local lines = {}
  for i, problem in ipairs(problems) do
    if i > 3 then
      break
    end
    for _, line in ipairs(rb.ui.kit.text.wrap({ { text = "▲ ", style = "ui.warn" }, { text = tostring(problem), style = "ui.warn" } }, width, { hang = 2 })) do
      lines[#lines + 1] = line
    end
  end
  return lines
end

local open_view

---Open the view over `state.mcp`. It renders when a server event arrives
---and on a key.
---@return rb.ui.kit.Win
function M.open()
  local kit = rb.ui.kit
  if open_view and open_view:is_mounted() then
    open_view:focus()
    return open_view
  end
  local function tone(row)
    return row.tone
  end
  local tbl = kit.Table.new({
    selectable = true,
    empty = "No MCP servers. Add them to mcp.json in the config directory, or to .mcp.json in the project.",
    columns = {
      { key = "glyph", title = " ", style = tone },
      { key = "name", title = "server", max = 24 },
      { key = "state", title = "state", style = tone },
      { key = "tools", title = "tools" },
      { key = "where", title = "scope", width = { grow = 1 }, style = "ui.muted" },
    },
  })
  local function selected(fn)
    return function(wctx)
      return fn((tbl:selected()), wctx)
    end
  end
  local win
  win = kit.Win.new({
    name = "mcp",
    style = "float",
    title = "mcp servers",
    redraw = "manual",
    child = tbl,
    keys = {
      ["<CR>"] = false,
      r = { selected(act("reconnect", "reconnecting")), desc = "reconnect" },
      e = { selected(toggle), desc = "on/off" },
      ["<Space>"] = selected(toggle),
      a = { selected(act("approve", "approving")), desc = "approve" },
      l = { selected(act("login", "signing in to")), desc = "sign in" },
    },
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 80
      local rows = M.rows(ctx.state)
      tbl:set_rows(rows)
      local boxes = { M.summary(rows), { child = tbl, size = { grow = 1 } } }
      local row = tbl:selected()
      if row then
        boxes[#boxes + 1] = kit.text.rule(nil, { text = row.name })
        boxes[#boxes + 1] = kit.text.stack(M.detail(row.server, width))
      end
      local problems = problem_lines(ctx.state, width)
      if #problems > 0 then
        boxes[#boxes + 1] = kit.text.rule(nil, { text = "config problems" })
        boxes[#boxes + 1] = kit.text.stack(problems)
      end
      return kit.layout.col(boxes)
    end,
  })
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "McpServers", "McpServerStatus" } })
  win:on("close", function()
    events:remove()
    if open_view == win then
      open_view = nil
    end
  end)
  open_view = win
  return win:mount()
end

local function open_mcp_view(ctx)
  M.open()
  return ctx.ipc.request("McpStatus", { session_id = ctx.session_id })
end

rb.ui.command.register("mcp", {
  group       = "Tools",
  description = "MCP servers: /mcp to manage them, /mcp <action> <server>",
  palette     = true,
  slash       = true,
  -- The view and its keys act on servers during a turn, so the command does
  -- too: a server's state is not the turn's.
  during_turn = "run",
  args        = {
    { name = "action", required = false, complete = ACTIONS },
    { name = "server", required = false },
  },
  run = function(ctx)
    local args = ctx.args or {}
    local action = args[1]
    local server = args[2]
    if not action or action == "" or not server or server == "" then
      return open_mcp_view(ctx)
    end
    if action == "callback" then
      return ctx.ipc.request("McpAuthCallback", {
        session_id   = ctx.session_id,
        server       = server,
        redirect_url = args[3] or "",
      })
    end
    for _, known in ipairs(ACTIONS) do
      if known == action then
        return ctx.ipc.request("McpServerAction", {
          session_id = ctx.session_id,
          server     = server,
          action     = action,
        })
      end
    end
    return open_mcp_view(ctx)
  end,
})

-- A note beside the status when a server waits for the user or failed.
-- Nothing when all is well.
rb.ui.statusline.segment("mcp", {
  render = function(state)
    local waiting, failed = 0, 0
    for _, server in ipairs(servers_of(state)) do
      if server.state == "needs_approval" or server.state == "needs_auth" then
        waiting = waiting + 1
      elseif server.state == "failed" then
        failed = failed + 1
      end
    end
    if failed > 0 then
      return { text = "mcp: " .. tostring(failed) .. " failed", style = "status.err" }
    end
    if waiting > 0 then
      return { text = "mcp: " .. tostring(waiting) .. " waiting", style = "status.warn" }
    end
    return nil
  end,
})

-- An @server:uri mention, beneath the user's message like a file mention:
--   ⎿ Included docs:docs://guide/intro (text/markdown)
rb.ui.renderer.register("content.resource_mention", {
  label = "Resource mention",
  render = function(block, ctx)
    local details = {}
    if type(block.mime_type) == "string" and block.mime_type ~= "" then
      details[#details + 1] = block.mime_type
    end
    if block.truncated then
      details[#details + 1] = "truncated"
    end
    local detail = #details > 0 and (" (" .. table.concat(details, ", ") .. ")") or ""
    return {
      kind = "line",
      spans = {
        { text = "  ⎿ ", style = "body.dim" },
        { text = "Included ", style = "body.dim" },
        { text = tostring(block.server or "?") .. ":" .. tostring(block.uri or "?"), style = "body" },
        { text = detail, style = "body.dim" },
      },
    }
  end,
})

return M
