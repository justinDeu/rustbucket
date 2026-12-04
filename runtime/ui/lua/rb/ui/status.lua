-- `/status`: the session at a glance in a kit window. Everything comes from
-- the UI's state (the daemon's status snapshot and the session view); a
-- figure the UI does not have says so instead of showing a guess.
--
-- `rb.ui.status.rows(state, width)` returns the lines, so a panel or another
-- window can show the same thing.

local M = {}

local function kit()
  return rb.ui.kit
end

local function tokens(n)
  n = math.max(0, math.floor((tonumber(n) or 0) + 0.5))
  local function short(value, unit)
    return (string.format("%.1f", value):gsub("%.0$", "")) .. unit
  end
  if n >= 1000000 then
    return short(n / 1000000, "M")
  elseif n >= 1000 then
    return short(n / 1000, "k")
  end
  return tostring(n)
end

local function money(dollars)
  if dollars < 0.005 then
    return "<$0.01"
  elseif dollars < 100 then
    return string.format("$%.2f", dollars)
  elseif dollars < 10000 then
    return string.format("$%.0f", dollars)
  end
  return string.format("$%.1fk", dollars / 1000)
end

-- `2h 10m`, `3d 4h`, `45s` from now until `at_ms`.
local function until_ms(at_ms)
  local left = math.floor(at_ms / 1000 - os.time())
  if left <= 0 then
    return "now"
  end
  local d, h, m = left // 86400, (left % 86400) // 3600, (left % 3600) // 60
  if d > 0 then
    return string.format("%dd %dh", d, h)
  elseif h > 0 then
    return string.format("%dh %dm", h, m)
  elseif m > 0 then
    return string.format("%dm", m)
  end
  return left .. "s"
end

local function str(value)
  return type(value) == "string" and value ~= "" and value or nil
end

local function home(path)
  local dir = os.getenv("HOME") or ""
  if dir ~= "" and path:sub(1, #dir) == dir then
    return "~" .. path:sub(#dir + 1)
  end
  return path
end

local MISSING = "not reported to the UI"

local function missing(why)
  return { { text = why or MISSING, style = "ui.muted" } }
end

-- What the git plugin last sent, as `main ↑2 ●3`, or nil.
local function git_line(state)
  local git = type(state.plugins) == "table" and state.plugins.git or nil
  local status = type(git) == "table" and git.status or nil
  if type(status) ~= "table" or status.repo ~= true then
    return nil
  end
  local name = str(status.branch) or (str(status.commit) and "@" .. status.commit)
  if not name then
    return nil
  end
  local spans = { { text = name, style = "ui.accent" } }
  for _, mark in ipairs({
    { "↑", "ahead", "ui.muted" },
    { "↓", "behind", "ui.muted" },
    { "●", "unstaged", "ui.warn" },
    { "+", "staged", "ui.ok" },
    { "?", "untracked", "ui.muted" },
    { "!", "conflicts", "ui.err" },
  }) do
    local n = tonumber(status[mark[2]])
    if n and n > 0 then
      spans[#spans + 1] = { text = " " .. mark[1] .. math.floor(n), style = mark[3] }
    end
  end
  return spans
end

-- The rows of the Session part.
local function session_rows(state, status)
  local model = str(state.model and state.model.current) or str(status.model)
  local provider = str(state.provider and state.provider.current) or str(status.provider)
  local effort = str(state.model and state.model.reasoning_effort) or str(status.effort)
  local mode = str(state.permission and state.permission.current_mode) or str(status.mode)
  local cwd = str(state.working_dir) or str(status.cwd)
  local rows = {}
  rows[#rows + 1] = { "model", model and {
    { text = model, style = "ui.kv.value" },
    effort and { text = " · " .. effort, style = "ui.muted" } or nil,
  } or missing("no model chosen") }
  rows[#rows + 1] = { "provider", provider or missing("no provider chosen") }
  local perm = mode and { { text = mode, style = "ui.statusline.perm." .. mode } } or missing()
  rows[#rows + 1] = { "mode", perm }
  rows[#rows + 1] = { "folder", cwd and home(cwd) or missing() }
  local roots = type(state.workspace_roots) == "table" and #state.workspace_roots or 0
  if roots > 1 then
    rows[#rows + 1] = { "", { { text = "+" .. (roots - 1) .. " added director" .. (roots == 2 and "y" or "ies"), style = "ui.muted" } } }
  end
  local git = git_line(state)
  if git then
    rows[#rows + 1] = { "branch", git }
  end
  rows[#rows + 1] = { "session", str(state.session_id) or missing("no session open") }
  return rows
end

---The lines of the view for `state` at `width`.
---@param state table
---@param width integer
---@return rb.ui.kit.Line[]
function M.rows(state, width)
  local k = kit()
  local text = k.text
  state = type(state) == "table" and state or {}
  local status = type(state.status) == "table" and state.status or {}
  local key_width = 11
  -- One bar length for every gauge, so the figures line up.
  local bar = math.max(8, math.min(28, width - key_width - 1 - 32))
  local opts = { width = width, key_width = key_width, gap = 1 }
  local lines = {}
  local function add(list)
    for _, line in ipairs(list) do
      lines[#lines + 1] = line
    end
  end
  local function section(title)
    if #lines > 0 then
      lines[#lines + 1] = text.line("")
    end
    lines[#lines + 1] = text.rule(width, { text = title })
  end

  section("Session")
  add(text.kv_lines(session_rows(state, status), opts))

  section("Usage")
  local context = type(status.context) == "table" and status.context or {}
  local used = tonumber(context.used) or 0
  local window = tonumber(context.window)
  local pct = tonumber(context.percent)
  if window and window > 0 then
    lines[#lines + 1] = k.Gauge.new({
      label = "context",
      label_width = key_width + 1,
      width = bar,
      ratio = pct and pct / 100 or used / window,
      text = string.format("%d%%  %s / %s", math.floor((pct or used * 100 / window) + 0.5), tokens(used), tokens(window)),
    }):render({ area = { width = width } })
  else
    add(text.kv_lines({ { "context", used > 0 and {
      { text = tokens(used), style = "ui.kv.value" },
      { text = "  the model's window is not known", style = "ui.muted" },
    } or missing("no response yet") } }, opts))
  end
  local usage = type(state.usage) == "table" and state.usage or {}
  local input = tonumber(usage.session_input_tokens) or 0
  local output = tonumber(usage.session_output_tokens) or 0
  local cache_read = tonumber(usage.session_cache_read_tokens) or 0
  local cache_write = tonumber(usage.session_cache_creation_tokens) or 0
  local token_spans
  if input + output + cache_read + cache_write > 0 then
    token_spans = {
      { text = "in " .. tokens(input), style = "ui.kv.value" },
      { text = " · out " .. tokens(output), style = "ui.kv.value" },
    }
    if cache_read + cache_write > 0 then
      token_spans[#token_spans + 1] = { text = " · cache read " .. tokens(cache_read) .. ", write " .. tokens(cache_write), style = "ui.muted" }
    end
  else
    token_spans = missing("none yet")
  end
  local cost = tonumber(status.session_cost)
  local cost_spans
  if cost == nil and type(status.last_usage) ~= "table" then
    cost_spans = missing("none yet")
  elseif cost == nil then
    cost_spans = missing("unknown: a response could not be priced")
  elseif cost <= 0 then
    cost_spans = { { text = "$0.00", style = "ui.kv.value" }, { text = "  nothing billed", style = "ui.muted" } }
  else
    cost_spans = { { text = money(cost), style = "ui.kv.value" } }
  end
  add(text.kv_lines({ { "tokens", token_spans }, { "cost", cost_spans } }, opts))
  local limits = type(status.rate_limits) == "table" and status.rate_limits or nil
  local any_limit = false
  for _, entry in ipairs({ { "5h limit", "five_hour" }, { "week limit", "weekly" } }) do
    local w = limits and limits[entry[2]]
    local left = type(w) == "table" and tonumber(w.percent_left) or nil
    if left then
      any_limit = true
      local figure = string.format("%d%% left", math.floor(left + 0.5))
      local reset = type(w) == "table" and tonumber(w.reset_at_ms)
      if reset then
        figure = figure .. " · resets in " .. until_ms(reset)
      end
      lines[#lines + 1] = k.Gauge.new({
        label = entry[1],
        label_width = key_width + 1,
        width = bar,
        ratio = 1 - left / 100,
        text = figure,
      }):render({ area = { width = width } })
    end
  end
  if not any_limit then
    add(text.kv_lines({ { "limits", missing("the provider reports none") } }, opts))
  end

  section("Client")
  local connection = type(state.daemon) == "table" and state.daemon.connection or nil
  local daemon_spans
  if type(connection) == "table" and connection.phase == "reconnecting" then
    daemon_spans = { { text = string.format("reconnecting %d/%d", tonumber(connection.attempt) or 1, tonumber(connection.max_attempts) or 1), style = "ui.warn" } }
  elseif type(connection) == "table" and connection.phase == "gave_up" then
    daemon_spans = { { text = "offline", style = "ui.err" } }
    if str(connection.error) then
      daemon_spans[#daemon_spans + 1] = { text = " · " .. connection.error, style = "ui.muted" }
    end
  else
    daemon_spans = { { text = "connected", style = "ui.ok" } }
    local what = type(state.daemon) == "table" and str(state.daemon.status)
    if what then
      daemon_spans[#daemon_spans + 1] = { text = " · " .. what, style = "ui.muted" }
    end
  end
  local work = {}
  for _, entry in ipairs({
    { "running_jobs", "job", "jobs" },
    { "running_agents", "agent", "agents" },
    { "queued_inputs", "queued message", "queued messages" },
  }) do
    local n = math.floor(tonumber(status[entry[1]]) or 0)
    if n > 0 then
      work[#work + 1] = n .. " " .. (n == 1 and entry[2] or entry[3])
    end
  end
  local mismatch = type(connection) == "table" and connection.build_mismatch or nil
  local version
  if type(mismatch) == "table" then
    version = {
      { text = "client " .. tostring(mismatch.client), style = "ui.kv.value" },
      { text = " · daemon " .. tostring(mismatch.daemon), style = "ui.warn" },
      { text = "  builds differ", style = "ui.warn" },
    }
  else
    version = missing()
  end
  add(text.kv_lines({
    { "daemon", daemon_spans },
    { "work", #work > 0 and table.concat(work, " · ") or missing("nothing running") },
    { "version", version },
    { "config", missing() },
  }, opts))
  return lines
end

local open_win

---Open the view, or bring the open one to the front.
---@return rb.ui.kit.Win
function M.open()
  local k = kit()
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local scroll = k.Scroll.new({ rows = {} })
  local win = k.Win.new({
    name = "status",
    style = "dialog",
    title = "status",
    child = scroll,
    -- The view mostly fits: the movement keys stay, out of the footer.
    keys = { j = "next", k = "prev", gg = "first", G = "last" },
    render = function(_, ctx)
      local width = math.max(20, (ctx.area and ctx.area.width or 72) - 1)
      scroll:set_rows(M.rows(ctx.state, width))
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

return M
