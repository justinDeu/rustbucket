-- The model picker built-in (`/model` with no argument): every model of
-- every registered provider as one aligned table, the provider dimmed
-- before the model, then the context window, the price and what the model
-- can do, as far as the daemon's catalog states them. The session's model
-- carries the current mark and is chosen first. `rb.ui.pickers.open`
-- ("model") reaches this through the `picker.model` surface, whose
-- replacement (rb.ui.replace) takes the picker over; this file registers
-- the shipped one as the chain's built-in.
--
-- The list comes from the daemon: the cached aggregate a `rb.ui.pickers.open`
-- opts table carries (filled by the host from the session snapshot) draws
-- at once, and a fresh `ListModels` answer (`rb.ui.ipc.send`) refreshes it
-- in place through `rb.ui.picker.refresh`, keeping the query and the
-- highlight. Enter sends `SetModel` with the provider-qualified id, so
-- choosing a model of another provider switches the provider with it.
--
-- The query is matched against the qualified id (`zai/glm-5`), so the
-- provider and the model cells each say where in that label they start
-- (`label_from`) and the matched characters are drawn in both.

local Pick = require("rb.ui.kit.pick")
local shared = require("rb.ui.pickers.shared")

-- `128000` -> `128k`, `2000000` -> `2m`. Nil for anything else.
local function short_context(window)
  if type(window) ~= "number" or window <= 0 then
    return nil
  end
  if window >= 1000000 then
    return string.format("%gm", window / 1000000)
  end
  return string.format("%dk", window // 1000)
end

-- `$3/$15` from per-million costs. Nil when either side is unknown.
local function short_cost(in_price, out_price)
  if type(in_price) ~= "number" or type(out_price) ~= "number" then
    return nil
  end
  return ("$%g/$%g"):format(in_price, out_price)
end

-- `reasoning, vision`: what the catalog says the model can do. Nil when
-- it says nothing.
local function features_of(value)
  local named = {}
  if value.reasoning then
    named[#named + 1] = "reasoning"
  end
  if value.vision then
    named[#named + 1] = "vision"
  end
  if #named == 0 then
    return nil
  end
  return table.concat(named, ", ")
end

local function text_width(text)
  return utf8.len(text) or #text
end

-- The columns a row may draw, by the name `rb.opt.ui.picker.columns.model`
-- gives them: the highlight group each draws in, how it aligns, and the
-- widest it grows.
local KNOWN = {
  provider = { style = "ui.picker.col.provider", cap = 20 },
  model = { cap = 48 },
  context = { style = "ui.picker.col.context", align = "right", cap = 6 },
  cost = { style = "ui.picker.col.cost", align = "right", cap = 14 },
  features = { style = "ui.picker.col.features", cap = 24 },
}

-- The text of one cell of `value`, nil when the row has none.
local function cell_text(name, value)
  if name == "provider" then
    return value.provider
  elseif name == "model" then
    return value.name
  elseif name == "context" then
    return short_context(value.context)
  elseif name == "cost" then
    return short_cost(value.cost_in, value.cost_out)
  elseif name == "features" then
    return features_of(value)
  end
  return nil
end

-- The rows of a model list. Per-item data lives in the item's `value`, so
-- a `picker.row` hook reads `vm.value.id` and its kin; the columns come
-- from the column names the option names, in that order, and a name the
-- builder does not know draws no cell. Every cell gets the width of the
-- widest cell of its column, so the rows line up, and a column that is
-- empty in every row (a price the catalog does not hold) costs no width.
--
-- `state` holds what the list is read from: `current` (the session's model,
-- bare or qualified), `current_provider`, `context_window` (of the current
-- model), `details` (the catalog's figures by qualified id), `columns` and
-- `glyphs`.
local function build_items(models, state)
  local details = state.details or {}
  local mark = state.glyphs.current or "●"
  local rows, at_current = {}, 1
  for i, id in ipairs(models) do
    local provider, name = id:match("^([^/]+)/(.+)$")
    provider = provider or ""
    name = name or id
    -- The daemon reports `current` as the bare model name (the qualified
    -- form is what `SetModel` takes), so the session's provider settles
    -- which provider's entry of that name is the current one. Without it,
    -- the name alone marks every entry that has it.
    local is_current
    if state.chosen ~= nil then
      is_current = id == state.chosen
    elseif state.current_provider ~= nil and state.current_provider ~= "" then
      is_current = id == state.current
        or (provider == state.current_provider and name == state.current)
    else
      is_current = id == state.current or name == state.current
    end
    local detail = details[id] or {}
    local value = {
      id = id,
      provider = provider,
      name = name,
      current = is_current,
      context = detail.context_window,
      cost_in = detail.input_per_mtok,
      cost_out = detail.output_per_mtok,
      reasoning = detail.reasoning or false,
      vision = detail.vision or false,
    }
    -- The window of the session's own model is in the snapshot even when
    -- the catalog list names none.
    if is_current and value.context == nil then
      value.context = state.context_window
    end
    if is_current then
      at_current = i
    end
    rows[#rows + 1] = { id = id, value = value, current = is_current }
  end

  -- The columns that have a cell somewhere, with the width each needs.
  local used = {}
  for _, cname in ipairs(state.columns) do
    local known = KNOWN[cname]
    if known then
      local widest = 0
      for _, row in ipairs(rows) do
        local text = cell_text(cname, row.value)
        if text and text ~= "" then
          widest = math.max(widest, text_width(text))
        end
      end
      if widest > 0 then
        used[#used + 1] = { name = cname, known = known, width = math.min(widest, known.cap) }
      end
    end
  end

  local items = {}
  for _, row in ipairs(rows) do
    local value = row.value
    local cells = {}
    local after_right = false
    for at, column in ipairs(used) do
      local text = cell_text(column.name, value) or ""
      -- Right after a right-aligned column the Kit's one space is not a
      -- gap: a left-aligned cell brings the second. The cells that show the
      -- label's own text keep their text, so the match lands where it was.
      local of_label = column.name == "provider" or column.name == "model"
      local pad_left = after_right and column.known.align ~= "right" and not of_label
      if pad_left then
        text = " " .. text
      end
      local cell = { text = text, style = column.known.style }
      -- A gap of two between the columns: the Kit adds one, the cell the
      -- other, on the side that faces its neighbour.
      local width = column.width
      if column.known.align == "right" then
        cell.align = "right"
        if at > 1 then
          width = width + 1
        end
      elseif at < #used then
        width = width + 1
      end
      if pad_left then
        width = width + 1
      end
      after_right = column.known.align == "right"
      cell.width = width
      if column.name == "provider" then
        cell.label_from = 0
      elseif column.name == "model" then
        cell.label_from = text_width(value.provider) + 1
        if value.current then
          cell.style = "ui.picker.current"
        end
      end
      cells[#cells + 1] = cell
    end
    items[#items + 1] = {
      label = value.id,
      icon = row.current and mark or " ",
      value = value,
      columns = cells,
    }
  end
  return items, at_current
end

-- The signature of a model list answer: refresh skips when nothing
-- changed, so an answer that repeats the cache leaves the list alone. The
-- figures count: a catalog that learned a price redraws the rows.
local function signature(models, state)
  local figures = {}
  for id, detail in pairs(state.details or {}) do
    figures[#figures + 1] = table.concat({
      id, tostring(detail.context_window), tostring(detail.input_per_mtok),
      tostring(detail.output_per_mtok), tostring(detail.reasoning), tostring(detail.vision),
    }, ",")
  end
  table.sort(figures)
  return table.concat(models, "\n") .. "\n@" .. tostring(state.current)
    .. ":" .. tostring(state.current_provider)
    .. ":" .. tostring(state.context_window)
    .. "\n" .. table.concat(figures, "\n")
end

-- One `rb.opt.ui.picker` option for this picker (`shared.opt`).
local function picker_opt(key)
  return shared.opt("model", key)
end

-- Open the picker. `opts` is what `rb.ui.pickers.open` carried, its
-- session and model context filled by the host: `session_id`, `models`
-- (provider-qualified ids, the cached aggregate), `current` and
-- `context_window` (of the current model), `current_provider` (the
-- session's provider, so a model name two providers share marks one row)
-- and `details` (the catalog's figures by qualified id). A caller may add
-- `on_choose(model)` to take the choice itself instead of switching the
-- session's model (`model` has `id`, `provider` and `name`), `chosen` (the
-- qualified id it marks current) and `title`.
local function open(opts)
  opts = opts or {}
  local columns = picker_opt("columns")
    or { "provider", "model", "context", "cost", "features" }
  local glyphs = rb.ui.surface.opt("picker", "glyphs", {}).model or {}
  local title = opts.title or picker_opt("titles") or "Models"
  local hints = picker_opt("hints")
  local models = opts.models or {}
  local source = {
    current = opts.current,
    chosen = opts.on_choose and (opts.chosen or "") or nil,
    current_provider = opts.current_provider,
    context_window = opts.context_window,
    details = opts.details,
    columns = columns,
    glyphs = glyphs,
  }
  local items, at_current = build_items(models, source)

  local state = { done = false, seen = signature(models, source) }

  local function stop_listening()
    if state.handle then
      state.handle:remove()
      state.handle = nil
    end
  end

  -- The listener lives exactly as long as the picker: a choice, a cancel
  -- and the empty-list close all end it.
  local function ended()
    state.done = true
    stop_listening()
  end

  local function close()
    if state.done then
      return
    end
    ended()
    if state.win then
      state.win:unmount()
      state.win = nil
    end
    rb.ui.picker.close("model")
  end

  state.win = Pick.open({
    id = "model",
    title = title,
    items = items,
    selected = at_current,
    footer = hints ~= false,
    on_select = function(item)
      ended()
      -- A caller that picks a model for something else than the session
      -- (`/settings`, the reviewer) takes the choice itself.
      if opts.on_choose then
        return opts.on_choose(item.value)
      end
      if not opts.session_id then
        rb.ui.notify({ text = "No session is open to set a model on.", level = "warn" })
        return
      end
      rb.ui.ipc.send("SetModel", { session_id = opts.session_id, model = item.value.id })
    end,
    on_cancel = ended,
  })

  -- The window is up, so the listener is registered after it: a mount that
  -- fails raises out of `open` before this, and no handler stays behind
  -- with a picker that never opened.
  state.handle = rb.ui.on("server.event", function(ctx)
    if state.done or ctx.type ~= "ModelList" then
      return
    end
    local payload = ctx.payload or {}
    local fresh = payload.models or {}
    local fresh_source = {
      current = payload.current,
      chosen = source.chosen,
      current_provider = opts.current_provider,
      context_window = payload.context_window,
      details = payload.details,
      columns = columns,
      glyphs = glyphs,
    }
    local seen = signature(fresh, fresh_source)
    if seen == state.seen then
      return
    end
    state.seen = seen
    if #fresh == 0 then
      close()
      rb.ui.notify({
        text = "No registered providers. Open /providers to register one.",
        level = "warn",
      })
      return
    end
    local rebuilt = build_items(fresh, fresh_source)
    rb.ui.picker.refresh("model", rebuilt)
  end, { types = { "ModelList" } })

  -- The fresh aggregate is asked for with the window up. The cached list
  -- draws until its answer lands.
  rb.ui.ipc.send("ListModels")
  return true
end

require("rb.ui.pickers.shipped").model = open
