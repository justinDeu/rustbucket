-- /agents: every live and finished child of the session as a kit window,
-- one row per run — the descendants indented under their parent — with
-- alias, status, model, tokens, elapsed time, the last action and the
-- badges of the run: an isolated copy (`wt`), a fork, a schema run, and an
-- isolated child whose changes no apply has taken yet (`unapplied`).
-- Enter opens a child (`rb.ui.agent.open`), `s` steers a running one, `x`
-- cancels one after a confirm that defaults to keeping it, `m` changes a
-- running child's permission mode — every row answers those. `r` resumes a
-- finished direct child, `a` applies an isolated child's changes after a
-- confirm, `D` discards them after a confirm that defaults to keeping
-- them. `/agents types` lists the definitions.
--
-- The view is the `agents` surface: `rb.ui.hook.set("agents.row", …)` keys
-- on the agent definition's name (or `*`) and rewrites a row, and
-- `agents.detail` replaces the pane under the table; `rb.ui.replace`
-- takes the whole window. The rows follow `state.runs.by_id`: the daemon
-- pushes `RunList` whenever a child starts, changes activity, tokens or
-- last action, or ends, and the window redraws on it and once a second
-- for the running clocks. No row is rebuilt per frame.

local agent_list = require("rb.ui.agent_list")
local agent_focus = require("rb.ui.agent_focus")
local visible = require("rb.ui.visible")
local detail_view = require("rb.ui.agents_view.detail")
local keys_view = require("rb.ui.agents_view.keys")
local Table = require("rb.ui.kit.table")

local text = rb.ui.kit.text
local kit = rb.ui.kit

local M = {}

-- The defaults of `rb.opt.ui.agents`, kept here too so the view draws the
-- same even where the option domain did not load.
local FALLBACK = {
  columns = { "glyph", "name", "state", "badges", "model", "tokens", "time", "action" },
  glyphs = { running = "●", succeeded = "✓", failed = "✗", cancelled = "⊘", waiting = "⏸", branch = "└ " },
  indent = "  ",
  badges = { wt = "wt", project = "git", fork = "fork", schema = "schema", unapplied = "unapplied" },
  text = {
    empty = "No agents. The session has no children yet; /agents types lists the definitions.",
    running = "running",
    done = "done",
    failed = "failed",
    cancelled = "cancelled",
    waiting = "waiting",
  },
  detail = { show = true, result_tree = true, max_files = 20 },
  width = { name = 24, model = 16 },
}

-- The column specs the table draws, by name.
local COLUMN_SPECS = {
  glyph = { key = "glyph", title = " " },
  name = { key = "name", title = "agent" },
  state = { key = "state", title = "state" },
  badges = { key = "badges", title = "" },
  model = { key = "model", title = "model" },
  tokens = { key = "tokens", title = "tok", align = "right" },
  time = { key = "time", title = "time", align = "right" },
  action = { key = "action", title = "last action", width = { grow = 1 } },
}
local CELL_KEYS = { "glyph", "name", "state", "badges", "model", "tokens", "time", "action" }

local function glyphs_of(opts)
  return type(opts.glyphs) == "table" and opts.glyphs or FALLBACK.glyphs
end

local function words_of(opts)
  return type(opts.text) == "table" and opts.text or FALLBACK.text
end

local function badges_of(opts)
  return type(opts.badges) == "table" and opts.badges or FALLBACK.badges
end

local function widths_of(opts)
  return type(opts.width) == "table" and opts.width or FALLBACK.width
end

-- A running child that waits on the user: its activity says so.
local function attention_of(run)
  return run.status == "running"
    and type(run.activity) == "string"
    and run.activity:find("approval", 1, true) ~= nil
end

-- The state key of a run: its status, or `waiting` while it wants the user.
local function state_key_of(run)
  if attention_of(run) then
    return "waiting"
  end
  return tostring(run.status or "waiting")
end

local function state_word_of(run, opts)
  local key = state_key_of(run)
  local words = words_of(opts)
  return words[key] or FALLBACK.text[key] or key
end

-- Siblings in draw order: running first, each group in start order.
local function order(runs)
  local out, rank = {}, {}
  for index, run in ipairs(runs) do
    rank[run] = index
    out[#out + 1] = run
  end
  table.sort(out, function(a, b)
    local running_a, running_b = a.status == "running", b.status == "running"
    if running_a ~= running_b then
      return running_a
    end
    local started_a, started_b = tonumber(a.started_at) or math.huge, tonumber(b.started_at) or math.huge
    if started_a ~= started_b then
      return started_a < started_b
    end
    return rank[a] < rank[b]
  end)
  return out
end

-- The runs as a forest: the session's own children as roots, each child
-- under its parent, in sibling order. Rows whose parent is neither the
-- session nor a known run are left out. A run that names no parent is a
-- root: the daemon names every run's parent, so a mirror without one is
-- partial, and a running child is shown, not dropped.
local function forest(runs, session_id)
  local by_parent, by_id = {}, {}
  for _, run in ipairs(runs) do
    by_id[run.id] = run
    local parent = run.parent_session_id
    if parent and parent ~= run.id then
      by_parent[parent] = by_parent[parent] or {}
      by_parent[parent][#by_parent[parent] + 1] = run
    end
  end
  local out, seen = {}, {}
  local function take(run, depth)
    if seen[run.id] then
      return
    end
    seen[run.id] = true
    out[#out + 1] = { run = run, depth = depth }
    for _, child in ipairs(order(by_parent[run.id] or {})) do
      take(child, depth + 1)
    end
  end
  for _, run in ipairs(order(runs)) do
    local depth = tonumber(run.depth)
    local parent = run.parent_session_id
    local root = depth ~= nil and depth <= 0
      or parent == nil
      or (session_id == nil or parent == session_id)
    if root then
      take(run, 0)
    end
  end
  return out
end

-- The plain facts of one row, the vm the `agents.row` hook and the cache
-- stand on. The drawn strings (`time`, `tokens`, `action`, `state`) are
-- part of it, so a row whose clock moved draws again.
local function row_vm(run, depth, opts, now)
  local usage = type(run.usage) == "table" and run.usage or nil
  local tokens
  if usage then
    local total = tonumber(usage.total_tokens)
    if not total then
      total = (tonumber(usage.input_tokens) or 0) + (tonumber(usage.output_tokens) or 0)
    end
    tokens = agent_list.format_tokens(total) or "–"
  end
  local elapsed
  if run.status == "running" and tonumber(run.started_at) then
    elapsed = now - tonumber(run.started_at)
  else
    elapsed = (tonumber(run.elapsed_ms) or 0) / 1000
  end
  local action = ""
  if type(run.last_action) == "string" and run.last_action ~= "" then
    action = visible(run.last_action)
  elseif run.status == "running" then
    action = visible(tostring(run.activity or ""))
  end
  return {
    v = 1,
    id = run.id,
    alias = visible(tostring(run.alias or agent_focus.name(run.focus or run.agent_id))),
    agent = run.agent_id,
    focus = run.focus,
    status = run.status,
    state = state_key_of(run),
    state_word = state_word_of(run, opts),
    attention = attention_of(run) and true or nil,
    background = run.background,
    model = run.model,
    activity = run.activity,
    last_action = run.last_action,
    started_at = run.started_at,
    elapsed_ms = run.elapsed_ms,
    usage = usage,
    tokens = tokens or "–",
    time = agent_list.format_elapsed(elapsed),
    action = action,
    result = run.result,
    depth = depth,
    isolation = run.isolation,
    fork = run.fork,
    schema = run.schema,
    changes = run.changes,
  }
end

-- The row the built-in draws, as table cells: `agents.detail`'s sibling
-- built-in is in `agents_view/detail.lua`.
local function builtin_row(vm, ctx)
  local opts = ctx and ctx.opts or {}
  local glyphs, badges = glyphs_of(opts), badges_of(opts)
  local widths = widths_of(opts)
  local list, joined = {}, {}
  for _, badge in ipairs(detail_view.badges(vm, badges)) do
    list[#list + 1] = { text = badge.word, style = "ui.agents.badge." .. badge.kind }
    joined[#joined + 1] = badge.word
  end
  local indent = type(opts.indent) == "string" and opts.indent or FALLBACK.indent
  local depth = tonumber(vm.depth) or 0
  local prefix = depth > 0 and string.rep(indent, depth) .. tostring(glyphs.branch or "└ ") or ""
  return {
    id = vm.id,
    alias = vm.alias,
    glyph = tostring(glyphs[vm.state] or "?"),
    name = text.ellipsize(vm.alias, math.max(4, (tonumber(widths.name) or 24) - text.width(prefix))),
    state = vm.state_word,
    badges = table.concat(joined, " "),
    model = visible(agent_list.short_model(vm.model)),
    tokens = vm.tokens,
    time = vm.time,
    action = vm.action,
    state_key = vm.state,
    depth = depth,
    indent_text = prefix,
    badge_list = list,
  }
end

-- One table row: the vm, the hook chain over the built-in, and the run
-- the keys act on. `false` from the chain hides the row.
local function make_row(run, depth, opts, width)
  local vm = row_vm(run, depth, opts, agent_list.now())
  local base = builtin_row(vm, { opts = opts })
  local key = type(vm.agent) == "string" and vm.agent ~= "" and vm.agent or "*"
  local drawn = rb.ui.hook.call("agents.row", key, vm, builtin_row, width)
  if drawn == false then
    return nil
  end
  if type(drawn) == "table" then
    for _, field in ipairs(CELL_KEYS) do
      if drawn[field] ~= nil then
        base[field] = drawn[field]
        if field == "badges" then
          base.badge_list = nil
        end
      end
    end
  end
  base.run = run
  base.vm = vm
  return base
end

-- The table of the view: like a kit Table, but the name cell carries its
-- indent and branch mark dimmed, and each badge draws in its own group.
local AgentsTable = Table:extend("AgentsTable")

local function cell_style(row, key)
  if key == "glyph" or key == "state" then
    return "ui.agents.glyph." .. tostring(row.state_key or "running")
  end
  if key == "name" then
    return "ui.agents.name"
  end
  if key == "model" or key == "tokens" or key == "time" then
    return "ui.agents.meta"
  end
  if key == "action" then
    return "ui.agents.action"
  end
  return nil
end

function AgentsTable:render_item(row, ctx)
  local width = math.tointeger(ctx.width) or 80
  local widths = self:_column_widths(width)
  local gap = string.rep(" ", self.opts.gap or 2)
  local selected = ctx.selected and self.opts.selectable
  local base = selected and "ui.agents.selected" or nil
  local line = text.line()
  for i, column in ipairs(self._columns) do
    if i > 1 then
      line:append(gap, base)
    end
    local w = widths[i]
    local key = column.key
    local style = base or cell_style(row, key)
    if key == "badges" and not selected and type(row.badge_list) == "table" then
      local used = 0
      for at, badge in ipairs(row.badge_list) do
        if at > 1 then
          line:append(" ", base)
          used = used + 1
        end
        line:append(text.ellipsize(badge.text, w - used), badge.style)
        used = used + text.width(badge.text)
      end
      line:append(string.rep(" ", math.max(0, w - used)), base)
    elseif key == "name" and not selected and type(row.indent_text) == "string" and row.indent_text ~= "" then
      local prefix = row.indent_text
      local name = text.ellipsize(tostring(row.name or ""), math.max(1, w - text.width(prefix)))
      line:append(prefix, "ui.agents.indent")
      line:append(text.pad(name, w - text.width(prefix), column.align), style)
    else
      local value = tostring(row[key] or "")
      line:append(text.pad(value, w, column.align), style)
    end
  end
  return line:pad(width, base)
end

---The rows of the table: one per run of the session and its descendants,
---children under their parent.
---@param state table
---@param session_id string?
---@param opts table?
---@param width integer?
---@return table[]
function M.rows(state, session_id, opts, width)
  opts = opts or {}
  local rows = {}
  for _, placed in ipairs(forest(agent_list.roster(state, true), session_id)) do
    local row = make_row(placed.run, placed.depth, opts, width or 80)
    if row then
      rows[#rows + 1] = row
    end
  end
  return rows
end

---The line over the table: how many run, how many finished. Every row
---counts, descendants included.
---@param rows table[]
---@return rb.ui.kit.Line
function M.summary(rows)
  local running = 0
  for _, row in ipairs(rows) do
    if row.run.status == "running" then
      running = running + 1
    end
  end
  local line = text.line()
  if running > 0 then
    local badge = text.badge(running .. " running", "warn")
    line:append(badge.text, badge.style)
    line:append("  ")
  end
  local finished = #rows - running
  if finished > 0 then
    line:append(finished .. " finished", "ui.agents.summary")
  end
  if #rows == 0 then
    line:append("0 children", "ui.agents.summary")
  end
  return line
end

-- The changes the view asked about and heard, per child: `{ rev, answer }`.
-- The window's own state: it lives as long as the view does.
local changes = {}

local function rev_of(run)
  local c = type(run.changes) == "table" and run.changes or nil
  if not c then
    return "none"
  end
  return string.format(
    "%s|%s|%s|%s|%s",
    tostring(run.status or ""),
    tostring(tonumber(c.files) or 0),
    tostring(tonumber(c.added) or 0),
    tostring(tonumber(c.removed) or 0),
    tostring(c.applied == true)
  )
end

-- Ask for the selected row's file list when it is a finished isolated
-- child whose answer is missing or stale: once per change.
local function fetch_changes(row, session_id)
  local run = row and row.run or nil
  if not run or not run.isolation or run.status == "running" or not session_id then
    return
  end
  local rev = rev_of(run)
  local held = changes[run.id]
  if held and held.rev == rev then
    return
  end
  changes[run.id] = { rev = rev, answer = held and held.answer or nil }
  rb.ui.agent.changes(run.id)
end

-- `ChildChangesListed`: keep the answer for the detail, marked with the
-- rev the roster had when it was asked.
local function store_changes(payload)
  if type(payload) ~= "table" then
    return
  end
  local id = payload.spawn_id
  local held = changes[id]
  changes[id] = { rev = held and held.rev or nil, answer = payload }
end

-- `ChildChangesApplied`: the apply settles the roster row (the daemon
-- pushes it), so the file list the view holds is stale — drop it, and the
-- next look asks again. The notice itself is the client's: the event
-- already lands as one notice line naming every conflicted and refused
-- path, so the view adds no second one.
local function applied(payload)
  if type(payload) ~= "table" then
    return
  end
  changes[payload.spawn_id] = nil
end

-- The `show`, `update` or `hide` function of a replacement installed over
-- the agents surface, when one was.
local function replacement(what)
  local spec = rb.ui.surface.get("agents")
  local held = spec and spec.replacement_fns
  local fn = held and held[what]
  if type(fn) == "function" then
    return fn
  end
  return nil
end

-- What the window draws when a replacement stands: `show` on its first
-- frame, `update` after, with the window's vm and the window. A node is
-- the frame; anything else — nil, `false`, a raise — leaves the frame to
-- the built-in view.
local function replaced(shown, vm, win)
  local fn = replacement(shown and "update" or "show")
  if not fn then
    return nil
  end
  local ok, node = pcall(fn, vm, win)
  if ok and type(node) == "table" then
    return node
  end
  return nil
end

-- The window that is open, so a second /agents brings it forward.
local open_view

---Open the view over `state.runs`. It renders when a run event arrives, on
---a key, and once a second for the running clocks.
---@return rb.ui.kit.Win
function M.open()
  if open_view and open_view:is_mounted() then
    open_view:focus()
    return open_view
  end
  changes = {}
  local opts = {}
  for _, key in ipairs({ "columns", "glyphs", "indent", "badges", "text", "detail", "width" }) do
    opts[key] = rb.ui.surface.opt("agents", key, {})
  end
  local columns = {}
  for _, name in ipairs(type(opts.columns) == "table" and opts.columns or FALLBACK.columns) do
    local spec = COLUMN_SPECS[name]
    if spec then
      local column = {}
      for field, value in pairs(spec) do
        column[field] = value
      end
      if name == "name" then
        column.max = tonumber(widths_of(opts).name) or 24
      elseif name == "model" then
        column.max = tonumber(widths_of(opts).model) or 16
      end
      columns[#columns + 1] = column
    end
  end
  local tbl = AgentsTable.new({
    selectable = true,
    empty = words_of(opts).empty or FALLBACK.text.empty,
    columns = columns,
  })
  local shown_replacement = false
  local revision = 0
  local win
  local function selected(fn)
    return function(wctx)
      return fn(tbl:selected(), wctx)
    end
  end
  local actions = {
    ["<CR>"] = { selected(keys_view.open), desc = "open" },
    s = { selected(keys_view.steer), desc = "steer" },
    x = { selected(keys_view.cancel), desc = "cancel" },
    m = { selected(keys_view.mode), desc = "mode" },
    r = { selected(keys_view.resume), desc = "resume" },
    a = { selected(keys_view.apply) },
    D = { selected(keys_view.discard) },
  }
  local function sync_actions()
    local row = tbl:selected()
    -- Only an owned, finished snapshot has apply and discard actions.
    -- Keep the bindings so a key still explains why it cannot run.
    local run = row and row.run
    local copy = run and run.isolation == "worktree" and run.status ~= "running"
      and (tonumber(run.depth) or 0) == 0 and type(run.changes) == "table" and not run.changes.applied
    local discard = copy and "discard" or nil
    local apply = copy and (tonumber(run.changes.files) or 0) > 0 and "apply" or nil
    if actions.a.desc ~= apply or actions.D.desc ~= discard then
      actions.a.desc, actions.D.desc = apply, discard
      win:update({ keys = actions })
    end
  end
  tbl:on("change", sync_actions)
  win = kit.Win.new({
    name = "agents",
    style = "float",
    title = "agents",
    redraw = "manual",
    refresh_ms = math.max(50, math.min(60000, tonumber(rb.ui.surface.opt("agents", "refresh_ms", {})) or 1000)),
    child = tbl,
    keys = actions,
    render = function(_, ctx)
      local width = ctx.area and ctx.area.width or 80
      revision = revision + 1
      local rows = M.rows(ctx.state, ctx.session_id, opts, width)
      tbl:set_rows(rows)
      local row, index = tbl:selected()
      index = index or 1
      sync_actions()
      fetch_changes(row, ctx.session_id)
      -- A replacement first: it takes the whole window.
      local vm = { v = revision, rows = rows, selected = index }
      local node = replaced(shown_replacement, vm, win)
      shown_replacement = true
      if node then
        return node
      end
      local boxes = { M.summary(rows), { child = tbl, size = { grow = 1 } } }
      -- `detail.show` is the view's: off draws no pane at all, hook
      -- included. The sections inside it have options of their own.
      local detail_on = not (type(opts.detail) == "table" and opts.detail.show == false)
      if row and detail_on then
        local detail_vm = { v = 1, run = row.run, changes = changes[row.run.id] and changes[row.run.id].answer }
        local detail = rb.ui.hook.call(
          "agents.detail",
          type(row.run.agent_id) == "string" and row.run.agent_id or "*",
          detail_vm,
          detail_view.node,
          width
        )
        if detail ~= false and detail ~= nil then
          boxes[#boxes + 1] = text.rule(nil, { text = row.alias })
          boxes[#boxes + 1] = detail
        end
      end
      return kit.layout.col(boxes)
    end,
  })
  -- What the daemon sends about the children changes the rows, the file
  -- lists and the badges of an apply.
  local events = rb.ui.on("server.event", function(ctx)
    local kind = ctx and ctx.type
    if kind == "ChildChangesListed" then
      store_changes(ctx.payload)
    elseif kind == "ChildChangesApplied" then
      applied(ctx.payload)
    end
    win:redraw()
  end, {
    types = { "RunList", "ChildSpawned", "ChildFinished", "ChildChangesListed", "ChildChangesApplied" },
  })
  win:on("close", function()
    local fn = replacement("hide")
    if fn then
      pcall(fn, win)
    end
    events:remove()
    if open_view == win then
      open_view = nil
    end
  end)
  open_view = win
  return win:mount()
end

-- The running children, to change the permission mode one works under. Bound
-- to `g` while an approval waits, so a stuck child can be put in a mode that
-- lets it go on. Choosing one asks the daemon for the modes it has.
function M.control(ctx)
  local items = {}
  for _, row in ipairs(M.rows(ctx and ctx.state, ctx and ctx.session_id)) do
    if row.run.status == "running" then
      items[#items + 1] = {
        label = row.glyph .. " " .. row.alias,
        detail = "change its permission mode",
        value = { id = row.id, name = row.alias },
      }
    end
  end
  if #items == 0 then
    return {
      kind = "notice",
      status = "warn",
      title = "No running agents",
      lines = { "/agents lists the children of this session." },
    }
  end
  rb.ui.picker.open({
    title = "Agent permission mode (Esc back)",
    items = items,
    on_select = function(item)
      return { kind = "ui_action", action = "agent.control." .. item.value.id }
    end,
  })
  return nil
end

return M
