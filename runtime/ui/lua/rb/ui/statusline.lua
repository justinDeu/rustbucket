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
    -- A search already has its own position among occurrences. The item
    -- number can stay fixed for several hits in a single message.
    local search = state.ui and state.ui.search
    if search and search.query and search.query ~= "" then return nil end
    local nav = state.ui and state.ui.nav
    if not (nav and nav.active and nav.count and nav.count > 0) then
      return nil
    end
    local idx = nav.index or 0
    return { text = "  " .. tostring(idx) .. "/" .. tostring(nav.count), style = "ui.statusline.mode.normal" }
  end,
})

-- Search counts occurrences from oldest to newest in both directions.
-- The box already shows a query while typing. Once the draft comes back,
-- keep the count ahead of the committed query so long text cannot hide it.
rb.ui.statusline.segment("search", {
  render = function(state)
    local search = state.ui and state.ui.search
    if not search then
      return nil
    end
    -- The visible query: committed query wins, otherwise the in-progress input.
    local query = search.query or search.input
    if query == nil or query == "" then
      if search.mode and search.reverse then
        return { text = "newest first", style = "ui.statusline.mode.search" }
      end
      return nil
    end
    local count = tonumber(search.match_count) or 0
    local paging = (tonumber(search.earlier) or 0) > 0
    local position = paging and "searching older messages…" or "no matches"
    if count > 0 then
      local pos = (tonumber(search.current) or 0) + 1
      position = pos .. "/" .. count
    end
    local counter = "[" .. position .. "]"
    local segment = { text = counter, style = "ui.statusline.mode.search" }
    if not search.mode then
      segment.text = counter .. " " .. tostring(query)
      segment.forms = { { text = counter, style = segment.style } }
    end
    return segment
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

-- How many teams the session has with members in them: `teams: 2`. A calm
-- count in the line's dim color, not an event. What a team does as it works
-- is the transcript's to show, and the `agents: N` of the status segment
-- counts the members that run.
rb.ui.statusline.segment("team_status", {
  render = function(state)
    local teams = state.teams or {}
    local count = 0
    for _, team in pairs(teams.by_id or {}) do
      if type(team) == "table" and (tonumber(team.member_count) or 0) > 0 then
        count = count + 1
      end
    end
    if count == 0 then
      return nil
    end
    return { text = "teams: " .. tostring(count), style = "body.dim" }
  end,
})

rb.ui.statusline.segment("pipeline_status", {
  render = function(state)
    local active = (state.pipelines and state.pipelines.active_count) or 0
    if active == 0 then
      return nil
    end
    return { text = "pipes: " .. tostring(active), style = "body.dim" }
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

-- The repository the folder is in: the branch, whether the tree is clean or
-- how many files changed, the commits ahead of and behind the upstream, and a
-- rebase, merge or the like that waits for the user. The daemon reads it
-- (`state.status.git`); nothing outside a repository. It shows less as the
-- line narrows (`rb.ui.statusline_git`).
rb.ui.statusline.segment("git", {
  render = function(state, ctx)
    return require("rb.ui.statusline_git").render(state, ctx)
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

-- Daemon status lines that describe a state the session is in until the
-- user acts, not something that happened: a cancel under way, a compaction,
-- a slash command that runs, a link that comes back, a key that waits for its
-- second press. Everything else in `state.daemon.status` is the last event
-- ("tool ran: read_file", "renamed: x", "2 agents"). The transcript and the
-- notice layer show those, and a stale one on the line reads as current.
local STANDING_DAEMON_STATUSES = {
  "^cancelling",
  "^interrupting",
  "^running /",
  "^compacting",
  "^reconnecting",
  "^Press Ctrl%-C again",
}

local function standing_status(status)
  for _, pattern in ipairs(STANDING_DAEMON_STATUSES) do
    if status:find(pattern) then
      return true
    end
  end
  return false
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
  -- message that requested tools and the next one, while the tools run and
  -- while the model infers afterwards. The daemon emits no deltas then, so
  -- this flag is the only signal that the turn is still in progress.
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

-- What the session is in, and only that: a turn waiting on the user
-- (`paused`), the auto reviewer judging a batch (`reviewing`), children that
-- run (`agents: N`) and the few standing daemon states above. The model's
-- own work (thinking, a tool that runs) is not here: the transcript's
-- spinner and tool cards show it, and the input box says a turn runs. Idle
-- says nothing.
rb.ui.statusline.segment("status", {
  render = function(state)
    -- While the link is down the connection segment says so.
    local link = state.daemon and state.daemon.connection
    if type(link) == "table" and link.phase ~= nil and link.phase ~= "connected" then
      return nil
    end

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
    end

    local active_runs = (state.runs and state.runs.active_count) or 0
    if active_runs > 0 then
      return { text = "agents: " .. tostring(active_runs), style = "body.dim" }
    end

    local daemon_status = state.daemon and state.daemon.status
    if type(daemon_status) == "string" and standing_status(daemon_status) then
      return { text = daemon_status, style = "body.dim" }
    end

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
-- folder, the git branch, then the context, limits and cost that the
-- usage-status component puts after it. The center leads with what the session is doing and holds what shows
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
