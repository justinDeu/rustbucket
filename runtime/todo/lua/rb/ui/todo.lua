-- The UI half of the todo plugin: the checklist panel (placed by the default layout), the statusline
-- segment and the card the transcript draws for a `todo_write` call. All of
-- it reads the list the session half sent with `rb.emit("items", ...)`, which
-- a render finds as `state.plugins.todo.items`.

local M = {}

local GLYPH = { completed = "✔", in_progress = "◼", pending = "◻" }

-- The items the daemon half last sent for the session on screen.
function M.items(state)
  local plugins = type(state) == "table" and state.plugins or nil
  local mine = type(plugins) == "table" and plugins.todo or nil
  local items = type(mine) == "table" and mine.items or nil
  return type(items) == "table" and items or {}
end

-- The counts of a list of items, whatever the daemon sent: an item of a
-- kind this code does not know counts as pending.
function M.counts(items)
  local done, active = 0, 0
  for _, item in ipairs(items) do
    if type(item) == "table" then
      if item.status == "completed" then
        done = done + 1
      elseif item.status == "in_progress" then
        active = active + 1
      end
    end
  end
  return { total = #items, completed = done, in_progress = active }
end

-- What an item says: the present-tense form while it is the one in progress.
local function label(item)
  if item.status == "in_progress" and type(item.active_form) == "string" and item.active_form ~= "" then
    return item.active_form
  end
  return tostring(item.content or "")
end

-- The most rows the checklist takes above the input, header included.
M.MAX_ROWS = 7

-- Spans and style of one item. The finished ones are dim and crossed out,
-- the one in progress takes the accent, the rest read as body text.
local function item_look(item)
  local status = GLYPH[item.status] and item.status or "pending"
  if status == "completed" then
    return status, "body.dim", "todo.done"
  elseif status == "in_progress" then
    return status, "todo.active", "todo.active"
  end
  return status, "todo.pending", "todo.pending"
end

local function item_rows(item, width, indent)
  local status, glyph_style, text_style = item_look(item)
  local rows = rb.ui.text.wrap({
    { text = indent .. GLYPH[status] .. " ", style = glyph_style },
    { text = label(item), style = text_style },
  }, width, { hang = #indent + 2 })
  local lines = {}
  for _, spans in ipairs(rows) do
    lines[#lines + 1] = { kind = "line", spans = spans }
  end
  return lines
end

local function header_row(counts)
  return {
    kind = "line",
    spans = { { text = string.format("Tasks %d/%d", counts.completed, counts.total), style = "todo.header" } },
  }
end

-- The rows of the checklist in at most `height` rows: a dim "Tasks 2/5"
-- header and the items indented under it. A list that does not fit gives up
-- its finished items first, as one `✔ N done` row, and then its tail, which
-- is the work furthest from being started. An item is never cut in the
-- middle.
function M.panel_rows(items, width, height)
  local counts = M.counts(items)
  if counts.total == 0 or height < 1 then
    return {}
  end
  local per_item = {}
  local total = 1
  for index, item in ipairs(items) do
    per_item[index] = item_rows(item, width, "  ")
    total = total + #per_item[index]
  end
  local rows = { header_row(counts) }
  local folded = 0
  local shown = {}
  for index = 1, #items do
    shown[index] = true
  end
  if total > height then
    -- All the finished items collapse into one row at once: a list that is
    -- over budget changes shape only once as items finish.
    for index, item in ipairs(items) do
      if item.status == "completed" then
        total = total - #per_item[index]
        folded = folded + 1
        shown[index] = false
      end
    end
    if folded > 0 then
      total = total + 1
    end
  end
  if folded > 0 then
    rows[#rows + 1] = {
      kind = "line",
      spans = { { text = string.format("  ✔ %d done", folded), style = "body.dim" } },
    }
  end
  local fits = total <= height
  -- When the tail is cut, the last row says how much.
  local room = height - #rows - (fits and 0 or 1)
  local used = 0
  for index = 1, #items do
    if shown[index] then
      local lines = per_item[index]
      if used + #lines > room then
        rows[#rows + 1] = {
          kind = "line",
          spans = { { text = string.format("  … %d more", #items - index + 1), style = "body.dim" } },
        }
        break
      end
      for _, line in ipairs(lines) do
        rows[#rows + 1] = line
      end
      used = used + #lines
    end
  end
  while #rows > height do
    table.remove(rows)
  end
  return rows
end

-- The checklist has no border and takes only the rows it needs: none while
-- the list is empty. `prepare` reports the count to a layout leaf that fits
-- its content.
-- The rows of the last list, kept while the list, the width and the height
-- stay the same: a frame then costs one pass over the items to build the key,
-- not a wrap of every item.
local cached = { key = nil, rows = nil }

local function cache_key(items, width, height)
  local parts = { width, height }
  for index, item in ipairs(items) do
    parts[#parts + 1] = tostring(item.status) .. "\1" .. label(item)
    if index >= 100 then
      break
    end
  end
  return table.concat(parts, "\2")
end

function M.prepare_panel(ctx)
  local items = M.items(ctx.state)
  if #items == 0 then
    return 0, function() return { kind = "vstack", children = {} } end
  end
  local area = ctx.area or {}
  local width = math.max(8, tonumber(area.width) or 36)
  local height = M.MAX_ROWS
  for _, bound in ipairs({ ctx.max_height, area.height }) do
    bound = tonumber(bound)
    if bound and bound > 0 then
      height = math.min(height, bound)
    end
  end
  local key = cache_key(items, width, height)
  if cached.key ~= key then
    cached.key, cached.rows = key, M.panel_rows(items, width, height)
  end
  local rows = cached.rows
  return #rows, function()
    return { kind = "vstack", children = rows }
  end
end

function M.render_panel(ctx)
  local rows, draw = M.prepare_panel(ctx)
  return draw(ctx)
end

---The rows of the /todo view at `width`: the counts, then every item
---wrapped under its glyph.
---@param items table[]
---@param width integer
---@return table[]
function M.view_rows(items, width)
  local counts = M.counts(items)
  if counts.total == 0 then
    return {}
  end
  local rows = {
    { kind = "line", spans = {
      { text = "Tasks ", style = "ui.title" },
      { text = string.format("%d/%d", counts.completed, counts.total), style = "ui.muted" },
    } },
  }
  for _, item in ipairs(items) do
    for _, line in ipairs(item_rows(item, width, "  ")) do
      rows[#rows + 1] = line
    end
  end
  return rows
end

local open_view

-- A full-size view independent of any layout. It renders on open, on a key
-- and when the daemon half sends a new list (`redraw = "manual"`).
function M.open_view()
  local kit = rb.ui.kit
  if open_view and open_view.win:is_mounted() then
    open_view.win:focus()
    return open_view.win
  end
  local view = { stale = true }
  view.scroll = kit.Scroll.new({ rows = {}, empty = "No todos." })
  view.win = kit.Win.new({
    name = "todo",
    style = "float",
    title = "todo",
    redraw = "manual",
    child = view.scroll,
    render = function()
      if view.stale then
        view.stale = false
        local items = rb.ui.plugin_state("todo", "items")
        items = type(items) == "table" and items or {}
        view.scroll:set_rows(function(width)
          return M.view_rows(items, width)
        end)
      end
      return view.scroll
    end,
  })
  local events = rb.ui.on("plugin.event", function(ctx)
    if ctx.plugin == "todo" then
      view.stale = true
      view.win:redraw()
    end
  end)
  view.win:on("close", function()
    events:remove()
    if open_view == view then
      open_view = nil
    end
  end)
  open_view = view
  return view.win:mount()
end

-- The statusline segment: `todo 2/5`, warm while an item is in progress and
-- green once every item is done. Nothing while the list is empty.
function M.render_segment(state)
  local counts = M.counts(M.items(state))
  if counts.total == 0 then
    return nil
  end
  local style = "body.dim"
  if counts.completed == counts.total then
    style = "status.ok"
  elseif counts.in_progress > 0 then
    style = "status.warn"
  end
  return { text = string.format("todo %d/%d", counts.completed, counts.total), style = style }
end

-- The transcript card of a `todo_write` call: a header with the counts, and
-- below it what the call changed. The call before its result shows the header
-- only.
local CHANGE = {
  added = { "+ ", "diff.ins.gutter", "body" },
  started = { "▶ ", "status.warn", "body.em" },
  completed = { "✓ ", "status.ok", "status.dim" },
  reopened = { "○ ", "body.dim", "body" },
  removed = { "- ", "diff.del", "status.dim" },
}
local MAX_CHANGE_ROWS = 8
local MAX_CHANGE_CELLS = 100

-- The card a `todo_write` call draws, as a `tool.call` hook of the tool
-- surface: one vm (see `runtime/doc/surfaces.md`, "tool"). Returning nil —
-- a call still streaming — leaves the built-in card.
function M.render_call(vm)
  local input = vm.input
  if type(input) ~= "table" then
    return nil
  end
  local todos = type(input.todos) == "table" and input.todos or {}
  local result = vm.result
  local glyph_style = "ui.tool.glyph.pending"
  if vm.status == "ok" then
    glyph_style = "ui.tool.glyph.ok"
  elseif vm.status == "err" or vm.status == "cancelled" then
    glyph_style = "ui.tool.glyph.err"
  end
  local counts = M.counts(todos)
  local spans = {
    { text = "● ", style = glyph_style },
    { text = vm.label, style = "ui.tool.label" },
  }
  if type(input.todos) ~= "table" then
    -- The call did not hold a list: the result says why.
  elseif counts.total == 0 then
    spans[#spans + 1] = { text = "  cleared", style = "ui.tool.summary" }
  else
    spans[#spans + 1] = {
      text = string.format("  %d of %d done", counts.completed, counts.total),
      style = "ui.tool.summary",
    }
  end
  local children = { { kind = "line", spans = spans } }

  if type(result) == "table" and result.is_error == true then
    local output = type(result.text) == "string" and result.text or "the call failed"
    children[#children + 1] = {
      kind = "line",
      spans = { { text = "  ⎿ " .. (output:match("^[^\n]*")), style = "ui.tool.output.err" } },
    }
  elseif type(result) == "table" and type(result.display) == "table" then
    local changes = type(result.display.changes) == "table" and result.display.changes or {}
    local more = math.max(0, #changes - MAX_CHANGE_ROWS) + (tonumber(result.display.more) or 0)
    for index = 1, math.min(#changes, MAX_CHANGE_ROWS) do
      local change = changes[index]
      local look = CHANGE[change.op] or CHANGE.added
      local text = tostring(change.content or "")
      if change.op == "started" and type(change.active_form) == "string" and change.active_form ~= "" then
        text = change.active_form
      end
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "  " .. look[1], style = look[2] },
          { text = rb.ui.text.ellipsize(text, MAX_CHANGE_CELLS), style = look[3] },
        },
      }
    end
    if more > 0 then
      children[#children + 1] = {
        kind = "line",
        spans = { { text = string.format("  … %d more changes", more), style = "ui.tool.hint" } },
      }
    end
  end
  return { kind = "card", style = "ui.tool.output", children = children }
end

-- A rewind changes the list with no call, so the daemon half is asked for
-- the list the cut transcript holds, and sends it to every client.
function M.sync_after_rewind()
  rb.ui.on("server.event", function()
    rb.ui.request("todo", "sync", {}, { on_reply = function() end })
  end, { types = { "SessionRewound" } })
end

return M
