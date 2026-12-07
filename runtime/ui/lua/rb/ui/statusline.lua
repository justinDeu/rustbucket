-- Statusline segments and default composition.

-- The statusline surface (runtime/doc/surfaces.md). Its options live in the
-- option file `rb.opt.ui.statusline` (the shipped composition included, at
-- the bottom of this file), its mode chip text included. Its groups are
-- `ui.statusline.bg`, `mode.<mode>`, `perm.<mode>`, `sep` and the per-segment
-- base `seg.<id>` stacked under every segment's spans. One hook: `segment`,
-- keyed by segment id, whose built-in is the segment's render and whose vm
-- is the state (`state.v = 1`). A replacement is not the surface's to take:
-- register a panel as "statusline" instead.
rb.ui.surface.define("statusline", {
  version = 1,
  groups = { "bg", "mode", "perm", "sep", "seg" },
  hooks = {
    segment = "row",
  },
})

-- The input mode, only when it is not the usual one: typing needs no chip.
-- The chip's words are the `mode` option's (`rb.opt.ui.statusline.mode`).
rb.ui.statusline.segment("mode", {
  render = function(state)
    local ui = state.ui or {}
    local mode = ui.mode or state.mode or "normal"
    local opt = rb.ui.surface.opt("statusline", "mode", state) or {}
    if mode == "insert" and not opt.show_insert then
      return nil
    end
    local text = (opt.text or {})[mode] or (" " .. mode:upper() .. " ")
    local style = "ui.statusline.mode." .. mode
    return { text = text, style = style }
  end,
})

-- Transcript navigation position: "item 3/12", only while in normal mode so
-- it makes plain both THAT you are navigating and WHERE in the transcript.
rb.ui.statusline.segment("nav_position", {
  render = function(state)
    local nav = state.ui and state.ui.nav
    if not (nav and nav.active and nav.count and nav.count > 0) then
      return nil
    end
    local idx = nav.index or 0
    return { text = "  " .. tostring(idx) .. "/" .. tostring(nav.count), style = "ui.statusline.mode.normal" }
  end,
})

-- Active transcript search. Shows the query and the current match position
-- (e.g. "search: foo [3/10]"), or "[no matches]" when the query hits nothing.
-- Appears while typing in search mode and while a committed query's highlights
-- are still active in normal mode.
rb.ui.statusline.segment("search", {
  render = function(state)
    local search = state.ui and state.ui.search
    if not search then
      return nil
    end
    -- The visible query: committed query wins, otherwise the in-progress input.
    local query = search.query or search.input
    if query == nil or query == "" then
      return nil
    end
    local count = tonumber(search.match_count) or 0
    local text
    if count == 0 then
      text = "search: " .. tostring(query) .. " [no matches]"
    else
      local cur = tonumber(search.current)
      -- `current` is a 0-based index into the matches list; show as 1-based.
      local pos = (cur == nil) and 1 or (cur + 1)
      text = "search: " .. tostring(query) .. " [" .. tostring(pos) .. "/" .. tostring(count) .. "]"
    end
    return { text = text, style = "ui.statusline.mode.search" }
  end,
})

rb.ui.statusline.segment("provider", {
  render = function(state)
    local provider = (state.provider and state.provider.current)
      or (state.session and state.session.provider)
      or "—"
    return { text = provider, style = "body.dim" }
  end,
})

-- The model alone: the provider is its own segment, and so is the effort.
-- While a child's view is open it is the child's model.
rb.ui.statusline.segment("model", {
  render = function(state)
    local observation = state.observation
    local runs = state.runs and state.runs.by_id
    local run = type(observation) == "table" and type(runs) == "table"
      and runs[observation.child_id] or nil
    if type(run) == "table" and type(run.model) == "string" and run.model ~= "" then
      return { text = run.model:match("([^/]+)$") or run.model, style = "body.dim" }
    end
    local model = (state.model and state.model.current)
      or (state.session and state.session.model)
      or "—"
    return { text = model, style = "body.dim" }
  end,
})

-- The reasoning effort of the model, when it has one.
rb.ui.statusline.segment("effort", {
  render = function(state)
    local effort = state.model and state.model.reasoning_effort
    if type(effort) ~= "string" or effort == "" then
      return nil
    end
    return { text = effort, style = "body.dim" }
  end,
})

-- The link to the daemon. Quiet while all is well.
rb.ui.statusline.segment("connection", {
  render = function(state)
    local link = state.daemon and state.daemon.connection
    if type(link) ~= "table" then
      return nil
    end
    if link.phase == "reconnecting" then
      return {
        text = "reconnecting " .. tostring(link.attempt or 1) .. "/" .. tostring(link.max_attempts or 1),
        style = "status.warn",
      }
    elseif link.phase == "gave_up" then
      return { text = "offline", style = "status.err" }
    elseif link.build_mismatch then
      return { text = "daemon build differs", style = "status.warn" }
    end
    return nil
  end,
})

-- The permission mode, colored by what it allows: `plan`, `regular`, `auto`
-- and `dangerous` each have a `ui.statusline.perm.<mode>` theme key.
rb.ui.statusline.segment("permission_mode", {
  render = function(state)
    local perm = (state.permission and state.permission.current_mode)
      or (state.session and state.session.permission_mode)
      or "—"
    local style = "ui.statusline.perm." .. perm
    if perm ~= "plan" and perm ~= "regular" and perm ~= "auto" and perm ~= "dangerous" then
      style = "status.dim"
    end
    return { text = perm, style = style }
  end,
})

-- The auto reviewer's provider circuit opened: calls that would be reviewed
-- are the user's cards until the turn ends or a review succeeds again.
rb.ui.statusline.segment("auto_review", {
  render = function(state)
    if not (state.permission and state.permission.auto_review_blocked) then
      return nil
    end
    return { text = "auto review blocked", style = "status.err" }
  end,
})

rb.ui.statusline.segment("team_status", {
  render = function(state)
    local teams = state.teams or {}
    local by_id = teams.by_id or teams
    local count = 0
    for _, _ in pairs(by_id) do
      count = count + 1
    end
    if count == 0 then
      return nil
    end
    return { text = "teams:" .. tostring(count), style = "team.message.agent" }
  end,
})

rb.ui.statusline.segment("pipeline_status", {
  render = function(state)
    local active = (state.pipelines and state.pipelines.active_count) or 0
    if active == 0 then
      return nil
    end
    return { text = "pipes:" .. tostring(active), style = "pipeline.event.label" }
  end,
})

rb.ui.statusline.segment("tokens", {
  render = function(state)
    local usage = state.usage or state.token_usage or {}

    -- Format a number with k/M suffix for compact display.
    local function fmt(n)
      if n == nil then return "—" end
      n = tonumber(n) or 0
      if n >= 1000000 then
        return string.format("%.1fM", n / 1000000)
      elseif n >= 1000 then
        return string.format("%.1fk", n / 1000)
      else
        return tostring(n)
      end
    end

    local ctx = usage.last_context_tokens
    local total = usage.session_total_tokens
    if total == nil then
      total = (usage.input or 0) + (usage.output or 0)
    end

    local cache_read = usage.session_cache_read_tokens or 0
    local cache_write = usage.session_cache_creation_tokens or 0

    if (total == 0 or total == nil) and (ctx == 0 or ctx == nil) then
      return { text = "—", style = "status.dim" }
    end

    local parts = {}
    if ctx ~= nil and ctx > 0 then
      parts[#parts + 1] = fmt(ctx) .. " ctx"
    end
    if total ~= nil and total > 0 then
      parts[#parts + 1] = fmt(total) .. " tok"
    end
    if cache_read > 0 then
      parts[#parts + 1] = "cr:" .. fmt(cache_read)
    end
    if cache_write > 0 then
      parts[#parts + 1] = "cw:" .. fmt(cache_write)
    end

    return { text = table.concat(parts, " "), style = "body.dim" }
  end,
})

-- The folder the session works in, by its own name.
rb.ui.statusline.segment("cwd", {
  render = function(state)
    local cwd = state.working_dir
      or (state.session and state.session.cwd)
      or "—"
    local name = cwd:match("([^/]+)/*$")
    return { text = name or cwd, style = "body.dim" }
  end,
})

-- The whole path of the working directory, with the home folder as `~`.
rb.ui.statusline.segment("cwd_path", {
  render = function(state)
    local cwd = state.working_dir
      or (state.session and state.session.cwd)
      or "—"
    local home = os.getenv("HOME") or ""
    if home ~= "" and cwd:sub(1, #home) == home then
      cwd = "~" .. cwd:sub(#home + 1)
    end
    return { text = cwd, style = "body.dim" }
  end,
})

-- How far up the transcript is scrolled, as the share of the way to the top.
-- Nothing at the live bottom: a number there would only read as a position
-- and move the rest of the line.
rb.ui.statusline.segment("scroll", {
  render = function(state)
    local scroll = tonumber(state.transcript and state.transcript.scroll_pct)
    if not scroll or scroll <= 0 then
      return nil
    end
    return { text = "↑" .. tostring(math.floor(scroll * 100 + 0.5)) .. "%", style = "body.dim" }
  end,
})

rb.ui.statusline.segment("diagnostics", {
  render = function(state)
    local diag = state.diagnostics or {}
    if #diag == 0 then
      return { text = "—", style = "status.dim" }
    end
    local errors = 0
    local warnings = 0
    for _, d in ipairs(diag) do
      if d.severity == "error" then
        errors = errors + 1
      elseif d.severity == "warning" then
        warnings = warnings + 1
      end
    end
    local parts = {}
    if errors > 0 then
      parts[#parts + 1] = "E:" .. tostring(errors)
    end
    if warnings > 0 then
      parts[#parts + 1] = "W:" .. tostring(warnings)
    end
    local style = errors > 0 and "status.err" or "status.warn"
    return { text = table.concat(parts, " "), style = style }
  end,
})

-- The files the UI was built from changed. The UI never rebuilds itself
-- mid-session, so this stays up until the client restarts.
rb.ui.statusline.segment("config_stale", {
  render = function(state)
    for _, d in ipairs(state.diagnostics or {}) do
      if d.kind == "config_stale" then
        return { text = d.message, style = "status.warn" }
      end
    end
    return nil
  end,
})

-- Daemon statuses the runtime emits during normal cycling. Treat these as
-- "idle" since they don't communicate anything more useful to the user than
-- the absence of activity.
local IDLE_DAEMON_STATUSES = {
  ["ready"] = true,
  ["idle"] = true,
  [""] = true,
}

-- The daemon announces a new session with "provider: x | model: y". The model
-- and provider already sit at the right of the line.
local function is_session_banner(status)
  return status:find("^provider: ") ~= nil and status:find(" | model: ", 1, true) ~= nil
end

local function streaming_in_flight(streaming)
  if type(streaming) ~= "table" then
    return false
  end
  if streaming.waiting then
    return true
  end
  if type(streaming.text) == "string" and streaming.text ~= "" then
    return true
  end
  if type(streaming.thinking) == "string" and streaming.thinking ~= "" then
    return true
  end
  local tool_uses = streaming.tool_uses
  if type(tool_uses) == "table" and next(tool_uses) ~= nil then
    return true
  end
  -- `tools_executing` is set for the entire window between an assistant
  -- message that requested tools and the next one — i.e. while the tools run
  -- AND while the model is inferring afterwards, before any new content
  -- streams. During that window the daemon emits no deltas, so this flag is
  -- the only signal that the turn is still in progress. Without it the status
  -- segment falls through to the stale daemon status ("tool ran: …") or "idle"
  -- and the turn looks finished while the model is still thinking.
  if streaming.tools_executing then
    return true
  end
  return false
end

local function approval_pending(state)
  local approval = state.approval
  if type(approval) ~= "table" then
    return false
  end
  return type(approval.batch) == "table" and next(approval.batch) ~= nil
end

rb.ui.statusline.segment("status", {
  render = function(state)
    -- While the link is down the connection segment says so.
    local link = state.daemon and state.daemon.connection
    if type(link) == "table" and link.phase ~= nil and link.phase ~= "connected" then
      return nil
    end

    local active_runs = (state.runs and state.runs.active_count) or 0

    -- A pending tool approval blocks the turn on the user, not the model:
    -- the turn is paused, whatever the daemon's last status said.
    if approval_pending(state) then
      return { text = "paused", style = "status.warn" }
    end

    local streaming = state.transcript and state.transcript.streaming
    if streaming_in_flight(streaming) then
      -- The auto reviewer judges a call of this batch before anything runs.
      local reviewing = state.transcript and state.transcript.reviewing
      if type(reviewing) == "table" and #reviewing > 0 then
        return { text = "reviewing", style = "status.warn" }
      end
      if #(streaming.tool_uses or {}) > 0 then
        return { text = "preparing tools", style = "status.warn" }
      elseif #(streaming.pending_tools or {}) > 0 then
        return { text = "running tools", style = "status.warn" }
      end
      -- A command that writes as it runs has a tail on screen: say so.
      local live = type(streaming) == "table" and streaming.live_output
      if type(live) == "table" and #live > 0 then
        return { text = "running", style = "status.warn" }
      end
      return { text = "thinking", style = "status.warn" }
    end

    if active_runs > 0 then
      return { text = "agents: " .. tostring(active_runs), style = "status.warn" }
    end

    local daemon_status = state.daemon and state.daemon.status
    if type(daemon_status) == "string"
      and daemon_status ~= ""
      and not IDLE_DAEMON_STATUSES[daemon_status]
      and not is_session_banner(daemon_status) then
      -- Surface meaningful daemon states (errors, cancellation, mode
      -- changes) instead of hiding them behind a generic "idle".
      local style = "status.dim"
      if daemon_status == "streaming" then
        style = "status.warn"
      elseif daemon_status:find("^error") or daemon_status:find("^tool error") then
        style = "status.err"
      end
      return { text = daemon_status, style = style }
    end

    -- Idle says nothing: the line stays as quiet as the owner's layout.
    return nil
  end,
})

-- The key that lists the shortcuts, while nothing is running and the input
-- takes text.
rb.ui.statusline.segment("shortcuts", {
  render = function(state)
    local ui = state.ui or {}
    if (ui.mode or "insert") ~= "insert" then
      return nil
    end
    local streaming = state.transcript and state.transcript.streaming
    if streaming_in_flight(streaming) or approval_pending(state) then
      return nil
    end
    return { text = "? shortcuts", style = "body.dim" }
  end,
})

-- The line has three groups. The left holds what the session is: model,
-- folder, then the context, limits and cost that the usage-status component
-- puts after it, and the git branch after the folder when the git plugin is
-- on. The center leads with what the session is doing and holds what shows
-- only when it has something to say. The right holds the shortcut hint and
-- the permission mode, flush right. When the line is narrow, the right
-- group's first segments drop first, then the center group, then the left
-- group's last.
--
-- The shipped composition is the `rb.opt.ui.statusline` option file's
-- defaults: one source for the line the UI draws and for what a user's
-- `rb.opt.ui.statusline.left = { ... }` overrides. A script that registers
-- its own composition claims the id first and this register stands down.
local statusline_opt = rb.opt.ui.statusline or {}
rb.ui.statusline.register(statusline_opt.id or "default", {
  left = statusline_opt.left or {},
  center = statusline_opt.center or {},
  right = statusline_opt.right or {},
  separator = statusline_opt.separator or "",
})
