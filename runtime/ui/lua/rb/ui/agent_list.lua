-- The children of the session as rows under the status line, with the keys
-- that move into them. Policy only: the host gives the roster
-- (`rb.ui.agent.list`), opening a child (`rb.ui.agent.open`), a panel that
-- takes keys, and a timer for the clock (`rb.ui.request_redraw_after`).
--
--   ● main                                    ↓ select · enter open
--     ◐ reviewer   sonnet-5.5 · 12.4k ctx · 1m03s · Read engine.rs
--     ✔ explorer   haiku-5.5 · 30.1k ctx · 2m10s · done
--
-- The list shows while a child runs, and for a minute after one finishes.
local M = {}

M.PANEL = "agent_list"
M.WINDOW_S = 60
M.MAX_ROWS = 6
M.HINT = "↓ select · enter open"
M.SPINNER = { "◐", "◓", "◑", "◒" }

-- The wall clock the run rows read, in unix seconds. The elapsed column and
-- the window that keeps a finished child both count from it, so a spec
-- replaces it with a fixed second: the roster it sends and the frame it
-- reads back then cannot straddle a second boundary. `agents_view` reads it
-- too, for the same reason.
M.now = os.time

local GLYPH = { succeeded = "✔", failed = "✗", cancelled = "−" }
local FINISHED_TEXT = { succeeded = "done", failed = "failed", cancelled = "cancelled" }
local MAX_ALIAS, MAX_MODEL = 16, 14

-- Which row has the selection: "main" or a child's run id. `top` is the
-- first child row on screen when the children do not all fit.
M.sel = nil
M.top = 1
-- When a finished child was first seen, for rosters without a start time.
local seen = {}

local function width(text) return rb.ui.text.width(text) end

local function pad(text, cells)
  return text .. string.rep(" ", math.max(0, cells - width(text)))
end

local function pad_left(text, cells)
  return string.rep(" ", math.max(0, cells - width(text))) .. text
end

-- "anthropic/claude-sonnet-5-5" -> "sonnet-5.5".
function M.short_model(model)
  if type(model) ~= "string" or model == "" then return "" end
  local name = model:match("([^/]+)$") or model
  name = name:gsub("^claude%-", ""):gsub("(%d)%-(%d)$", "%1.%2")
  return name
end

function M.format_tokens(n)
  n = tonumber(n)
  if not n or n <= 0 then return nil end
  if n < 1000 then return string.format("%d", n) end
  if n < 1000000 then return string.format("%.1fk", n / 1000) end
  return string.format("%.1fM", n / 1000000)
end

function M.format_elapsed(seconds)
  seconds = math.max(0, math.floor(tonumber(seconds) or 0))
  if seconds < 60 then return string.format("%ds", seconds) end
  if seconds < 3600 then return string.format("%dm%02ds", seconds // 60, seconds % 60) end
  return string.format("%dh%02dm", seconds // 3600, (seconds % 3600) // 60)
end

local function tokens_of(run)
  local context = tonumber(run.last_context_tokens)
  return context and context > 0 and M.format_tokens(context) or nil
end

local function elapsed_of(run, now)
  local started = tonumber(run.started_at)
  if run.status == "running" then
    if started then return now - started end
    return (tonumber(run.elapsed_ms) or 0) / 1000
  end
  return (tonumber(run.elapsed_ms) or 0) / 1000
end

-- When a finished child stops being listed, in unix seconds.
local function expires_at(run, now)
  local started, elapsed = tonumber(run.started_at), tonumber(run.elapsed_ms)
  local finished
  if started and elapsed then
    finished = started + elapsed / 1000
  else
    seen[run.id] = seen[run.id] or now
    finished = seen[run.id]
  end
  return finished + M.WINDOW_S
end

local function sorted(runs)
  local order = {}
  for index, run in ipairs(runs) do order[run] = index end
  table.sort(runs, function(a, b)
    local sa, sb = tonumber(a.started_at) or math.huge, tonumber(b.started_at) or math.huge
    if sa ~= sb then return sa < sb end
    return order[a] < order[b]
  end)
  return runs
end

-- The runs of the session as `state.runs.by_id` has them, with their `id`.
-- A frame reads the state it was given: the roster `rb.ui.agent.list`
-- returns is the one the client has now, which a frame may not have yet.
---The run rows of the session. `all` also counts the descendants a
---`RunList` carries (`depth` past zero): the sidebar lists direct children
---only, the `/agents` view indents the whole forest.
---@param state table
---@param all boolean? also rows at `depth` past zero
---@return table[]
function M.roster(state, all)
  local runs = type(state) == "table" and state.runs or nil
  local by_id = type(runs) == "table" and runs.by_id or nil
  local out = {}
  if type(by_id) == "table" then
    for id, run in pairs(by_id) do
      if type(run) == "table" and (all or (tonumber(run.depth) or 0) == 0) then
        run.id = run.id or id
        out[#out + 1] = run
      end
    end
  end
  table.sort(out, function(a, b) return a.id < b.id end)
  return out
end

-- The agents to list, as a tree under main: main's children, and the
-- children of each agent on the way from main to the one on screen, so the
-- list always shows where the screen is and what can be entered from it. Of
-- those, the running ones, the ones that finished within the window, and the
-- ones on the way. Also when the list should be drawn again.
function M.children(state)
  local now = M.now()
  local observation = type(state) == "table" and state.observation or nil
  local viewed = type(observation) == "table" and observation.child_id or nil
  local rows = M.roster(state, true)
  local by_id = {}
  for _, run in ipairs(rows) do by_id[run.id] = run end
  local path = {}
  local at = viewed and by_id[viewed]
  while at and not path[at.id] do
    path[at.id] = true
    at = by_id[at.parent_session_id]
  end
  local kept, wake = {}, nil
  local alive = {}
  for _, run in ipairs(rows) do
    alive[run.id] = true
    local listed = (tonumber(run.depth) or 0) == 0 or path[run.parent_session_id]
    if path[run.id] then
      kept[#kept + 1] = run
      if run.status == "running" then wake = math.min(wake or 1000, 1000) end
    elseif listed and run.status == "running" then
      kept[#kept + 1] = run
      wake = math.min(wake or 1000, 1000)
    elseif listed then
      local left = expires_at(run, now) - now
      if left > 0 then
        kept[#kept + 1] = run
        -- `elapsed_ms / 1000` leaves a fraction, and the redraw takes whole
        -- milliseconds only.
        wake = math.min(wake or math.huge, math.ceil(left * 1000) + 100)
      end
    end
  end
  for id in pairs(seen) do
    if not alive[id] then seen[id] = nil end
  end
  -- Tree order: each agent right after its parent, siblings by start.
  local is_kept, under = {}, {}
  for _, run in ipairs(kept) do is_kept[run.id] = true end
  local tops = {}
  for _, run in ipairs(sorted(kept)) do
    local parent = run.parent_session_id
    if parent and is_kept[parent] then
      under[parent] = under[parent] or {}
      table.insert(under[parent], run)
    else
      tops[#tops + 1] = run
    end
  end
  local out = {}
  local function walk(list)
    for _, run in ipairs(list) do
      out[#out + 1] = run
      if under[run.id] then walk(under[run.id]) end
    end
  end
  walk(tops)
  return out, wake
end

-- Rows in selection order: "main", then the children.
local function ids(children)
  local out = { "main" }
  for _, run in ipairs(children) do out[#out + 1] = run.id end
  return out
end

local last_index = 1
local function selection(order)
  for index, id in ipairs(order) do
    if id == M.sel then
      last_index = index
      return index
    end
  end
  -- The selected child left the list: stay near where it was.
  last_index = math.max(1, math.min(last_index, #order))
  M.sel = order[last_index]
  return last_index
end

local function line(spans) return { kind = "line", spans = spans } end

local function fit_spans(spans, cells, selected)
  -- Fill the row so a selection is a band, and cut what overflows.
  local used = 0
  for _, span in ipairs(spans) do used = used + width(span.text) end
  if used > cells then
    local over = used - cells
    for i = #spans, 1, -1 do
      local keep = width(spans[i].text) - over
      if keep >= 1 then
        spans[i].text = rb.ui.text.ellipsize(spans[i].text, keep)
        used = cells
        break
      end
      over = over - width(spans[i].text)
      table.remove(spans)
    end
  end
  if selected then
    for _, span in ipairs(spans) do span.style = "agents.selected" end
    if used < cells then
      spans[#spans + 1] = { text = string.rep(" ", cells - used), style = "agents.selected" }
    end
  end
  return spans
end

-- The spinner steps with the child's own clock, so a child without a start
-- time holds still and a frame does not change between two reads in a second.
local function glyph_of(run, elapsed)
  if run.status == "running" then
    if tostring(run.activity or ""):find("approval", 1, true) then
      return "⏸", "agents.waiting"
    end
    return M.SPINNER[(math.floor(elapsed) % #M.SPINNER) + 1], "agents.running"
  end
  return GLYPH[run.status] or "✗", "agents." .. (GLYPH[run.status] and run.status or "failed")
end

function M.action_of(run)
  if run.status == "cancelled" and run.activity == "paused" then return "paused" end
  if run.status ~= "running" then return FINISHED_TEXT[run.status] or tostring(run.status or "") end
  if run.activity == "awaiting approval" or run.activity == "waiting to retry" then
    return run.activity
  end
  if run.activity == "writing" then return "Writing a response" end
  local action = run.last_action
  if type(action) == "string" and action ~= "" then return action end
  return tostring(run.activity or "")
end

-- The rows for the list, at most MAX_ROWS of them.
function M.rows(children, cells, ctx)
  local now = M.now()
  local focus = ctx.focus == M.PANEL
  local observation = ctx.state and ctx.state.observation
  local viewed = type(observation) == "table" and observation.child_id or nil
  local order = ids(children)
  local sel = selection(order)

  local alias_w, model_w, tok_w, time_w = 0, 0, 0, 0
  local has_tokens = false
  local cells_of = {}
  for index, run in ipairs(children) do
    local alias = rb.ui.text.ellipsize(tostring(run.alias or run.agent_id or "agent"), MAX_ALIAS)
    local model = rb.ui.text.ellipsize(M.short_model(run.model), MAX_MODEL)
    local tok = (tokens_of(run) or "–")
    has_tokens = has_tokens or tok ~= "–"
    local seconds = elapsed_of(run, now)
    local time = M.format_elapsed(seconds)
    cells_of[index] = { alias = alias, model = model, tok = tok, time = time, seconds = seconds }
    alias_w = math.max(alias_w, width(alias))
    model_w = math.max(model_w, width(model))
    tok_w = math.max(tok_w, width(tok))
    time_w = math.max(time_w, width(time))
  end

  local rows = {}
  -- The agent on screen is marked: ● main, or ▸ on the child whose view
  -- is open (main then reads ○).
  local main_spans = {
    { text = "  " .. (viewed and "○" or "●") .. " ", style = viewed and "agents.main" or "agents.current" },
    { text = "main", style = "agents.main" },
  }
  if not focus and ctx.mode ~= "normal" then
    local used = width(main_spans[1].text) + 4
    local gap = cells - used - width(M.HINT) - 1
    if gap >= 2 then
      main_spans[#main_spans + 1] = { text = string.rep(" ", gap) .. M.HINT, style = "agents.hint" }
    end
  end
  rows[1] = line(fit_spans(main_spans, cells, focus and sel == 1))

  -- The children that fit under main: all, or a window with a "+N more".
  local room = M.MAX_ROWS - 1
  local count = #children
  local shown = count <= room and count or room - 1
  if count > 0 then
    local selected_child = sel - 1
    if selected_child >= 1 then
      if selected_child < M.top then M.top = selected_child end
      if selected_child > M.top + shown - 1 then M.top = selected_child - shown + 1 end
    end
    M.top = math.max(1, math.min(M.top, count - shown + 1))
  end
  for slot = 1, shown do
    local index = M.top + slot - 1
    local run, c = children[index], cells_of[M.top + slot - 1]
    local glyph, glyph_style = glyph_of(run, c.seconds)
    local spans = {
      { text = (run.id == viewed and "▸ " or "  ") .. "  " .. string.rep("  ", tonumber(run.depth) or 0),
        style = run.id == viewed and "agents.current" or "agents.main" },
      { text = glyph .. " ", style = glyph_style },
      { text = pad(c.alias, alias_w) .. "  ", style = "agents.alias" },
    }
    -- A column nobody has a value for leaves out.
    if model_w > 0 then
      spans[#spans + 1] = { text = pad(c.model, model_w) .. " · ", style = "agents.meta" }
    end
    if has_tokens then
      spans[#spans + 1] = {
        text = pad_left(c.tok, tok_w) .. (c.tok == "–" and "    " or " ctx") .. " · ", style = "agents.meta",
      }
    end
    spans[#spans + 1] = { text = pad(c.time, time_w), style = "agents.meta" }
    local action = M.action_of(run)
    if action ~= "" then
      spans[#spans + 1] = { text = " · " .. action, style = "agents.action" }
    end
    rows[#rows + 1] = line(fit_spans(spans, cells, focus and sel == index + 1))
  end
  if count > shown then
    local hidden = count - shown
    rows[#rows + 1] = line(fit_spans({
      { text = string.format("    +%d more", hidden), style = "agents.meta" },
    }, cells, false))
  end
  return rows
end

function M.prepare(ctx)
  local area = ctx.area or {}
  local cells = math.max(8, tonumber(area.width) or 80)
  local children, wake = M.children(ctx.state)
  if #children == 0 then
    M.sel = nil
    M.top = 1
    return 0, function() return { kind = "vstack", children = {} } end
  end
  if wake then rb.ui.request_redraw_after(wake) end
  local rows = M.rows(children, cells, ctx)
  return #rows, function() return { kind = "vstack", children = rows } end
end

function M.render(ctx)
  local _, draw = M.prepare(ctx)
  return draw()
end

-- Keys ---------------------------------------------------------------------

local function order_now(ctx)
  return ids((M.children(ctx and ctx.state)))
end

local function move(ctx, delta)
  local order = order_now(ctx)
  local index = selection(order)
  if delta < 0 and index == 1 then
    rb.ui.focus.input()
    return
  end
  index = math.max(1, math.min(#order, index + delta))
  M.sel = order[index]
end

local function down_from_input(ctx)
  local children = M.children(ctx and ctx.state)
  if #children == 0 or rb.ui.input.get().browsing_history then
    rb.ui.action.run("input.move_down")
    return
  end
  local row, rows = rb.ui.input.cursor_row()
  if row >= rows - 1 then
    local view = ctx.state.observation
    M.sel = view and view.child_id or "main"
    rb.ui.focus.panel(M.PANEL)
  else
    rb.ui.action.run("input.move_down")
  end
end

local function open_selected(ctx)
  local order = order_now(ctx)
  local id = order[selection(order)]
  if id == "main" then
    rb.ui.agent.main()
  else
    rb.ui.agent.open(id)
  end
end

local function leave(ctx)
  rb.ui.focus.input()
  if ctx and ctx.state and ctx.state.observation then rb.ui.agent.back() end
end

rb.ui.panel.register(M.PANEL, {
  group = "status",
  description = "Child agents under the status line",
  captures_keys = true,
  prepare = M.prepare,
  render = M.render,
})

rb.ui.action.register("agents.down", down_from_input, {
  description = "Down: the next input row, or into the agent list from the last one",
})
rb.ui.action.register("agents.next", function(ctx) move(ctx, 1) end,
  { description = "Select the next agent" })
rb.ui.action.register("agents.prev", function(ctx) move(ctx, -1) end,
  { description = "Select the previous agent, or return to the input" })
rb.ui.action.register("agents.open", open_selected,
  { description = "Open the selected agent, or return to the main view" })
rb.ui.action.register("agents.leave", leave,
  { description = "Return to the input and go up one level" })
rb.ui.action.register("agents.input", function() rb.ui.focus.input() end,
  { description = "Return to the current input" })

rb.ui.keymap.set("insert", "<Down>", "agents.down", { desc = "Move down, or into the agent list" })
local function bind(key, action, desc)
  rb.ui.keymap.set("insert", key, action, { context = M.PANEL, desc = desc })
end
-- Only the arrows move: every letter must stay free to type, and a letter
-- nothing binds takes the keyboard back to the input.
bind("<Down>", "agents.next", "Next agent")
bind("<Up>", "agents.prev", "Previous agent")
bind("<Enter>", "agents.open", "Open the agent")
bind("<Esc>", "agents.input", "Return to input")

return M
