-- The model picker built-in (`/model` with no argument): every model of
-- every registered provider, each row under its provider's heading, the
-- session's current model marked and chosen first. `rb.ui.pickers.open`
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

-- The rows of a model list. Per-item data lives in the item's `value`, so
-- a `picker.row` hook reads `vm.value.id` and its kin; the columns come
-- from the column names the option names, in that order, and a name the
-- builder does not know draws an empty cell.
local function build_items(models, current, context_window, columns, glyphs)
  local items, at_current = {}, 1
  local last_provider = nil
  local mark = glyphs.current or "●"
  for i, id in ipairs(models) do
    local provider, name = id:match("^([^/]+)/(.+)$")
    provider = provider or ""
    name = name or id
    -- The daemon reports `current` as the bare model name (the qualified
    -- form is what `SetModel` takes), so either spelling marks the entry.
    local is_current = id == current or name == current
    local value = {
      id = id,
      provider = provider,
      name = name,
      current = is_current,
    }
    -- The context window is known for the session's model only, from the
    -- snapshot the opts table carried. Costs and reasoning effort are not
    -- in the client's state; a later wave fills them in.
    if is_current and context_window ~= nil then
      value.context = context_window
    end
    local cells = {}
    for _, cname in ipairs(columns) do
      local text = ""
      if cname == "model" then
        text = name
        if is_current then
          text = mark .. " " .. text
        end
      elseif cname == "provider" then
        text = provider
      elseif cname == "context" then
        text = short_context(value.context)
      elseif cname == "cost" then
        text = short_cost(value.cost_in, value.cost_out)
      end
      cells[#cells + 1] = { text = text or "" }
    end
    if is_current then
      at_current = i
    end
    items[#items + 1] = {
      label = id,
      section = (provider ~= last_provider and provider ~= "") and provider or nil,
      style = is_current and "ui.picker.current" or nil,
      value = value,
      columns = cells,
    }
    last_provider = provider
  end
  return items, at_current
end

-- A column that is empty in every row is left out, so an unknown figure
-- (a cost the client does not hold) costs no width: `shared.drop_empty_columns`.

-- The signature of a model list answer: refresh skips when nothing
-- changed, so an answer that repeats the cache leaves the list alone.
local function signature(models, current, context_window)
  return table.concat(models, "\n") .. "\n@" .. tostring(current)
    .. ":" .. tostring(context_window)
end

-- One `rb.opt.ui.picker` option for this picker (`shared.opt`).
local function picker_opt(key)
  return shared.opt("model", key)
end

-- Open the picker. `opts` is what `rb.ui.pickers.open` carried, its
-- session and model context filled by the host: `session_id`, `models`
-- (provider-qualified ids, the cached aggregate), `current` and
-- `context_window` (of the current model).
local function open(opts)
  opts = opts or {}
  local columns = picker_opt("columns") or { "model", "provider", "context", "cost" }
  local glyphs = rb.ui.surface.opt("picker", "glyphs", {}).model or {}
  local title = picker_opt("titles") or "Models"
  local hints = picker_opt("hints")
  local models = opts.models or {}
  local items, at_current =
    build_items(models, opts.current, opts.context_window, columns, glyphs)
  shared.drop_empty_columns(items, #columns)

  local state = { done = false, seen = signature(models, opts.current, opts.context_window) }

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
    local seen = signature(fresh, payload.current, payload.context_window)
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
    local rebuilt =
      build_items(fresh, payload.current, payload.context_window, columns, glyphs)
    shared.drop_empty_columns(rebuilt, #columns)
    rb.ui.picker.refresh("model", rebuilt)
  end, { types = { "ModelList" } })

  -- The fresh aggregate is asked for with the window up. The cached list
  -- draws until its answer lands.
  rb.ui.ipc.send("ListModels")
  return true
end

require("rb.ui.pickers.shipped").model = open
