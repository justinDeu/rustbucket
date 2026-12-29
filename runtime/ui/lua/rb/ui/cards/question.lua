-- The question card: what the daemon waits on the user for, of the kinds
-- `trust`, `grant`, `plugin` and `elicitation`, drawn from the view-model
-- Rust builds (`rb.ui.question.view`). The `model` kind — the daemon's
-- `ask` tool — draws in `rb.ui.cards.ask`, on this surface, and this module
-- sends it there.
--
-- The card is a surface (runtime/doc/surfaces.md): `question.render`
-- decorates the whole card (keyed by the question's kind), `question.option`
-- one option row (keyed by the option's id), and
-- `rb.ui.replace("question", { show = ..., update = ..., hide = ... })`
-- takes the card over. The card's own state — which row is in focus, what
-- the form holds — belongs to this module, as `vm.ui`, and `_rev` counts its
-- changes so the surface cache never replays a stale card.
--
-- Rust drives the module: `render(vm, ctx)` draws a frame (`ctx` carries the
-- screen's width and height, how many questions wait, whether an answer went
-- out and why one was refused), `key(vm, key)` takes one key and returns the
-- string `"answered"` when an answer went out, and `hide(id)` drops the
-- state of a question that closed. Tab and ↑↓ move, Enter picks the option
-- in focus, a digit picks an option, Space steps a switch, PgUp/PgDn scroll
-- the body, Esc declines. Answers go through `rb.ui.question`, so a card a
-- replacement draws answers the same way while Rust routes the keys here.

-- `rb.ui.markdown` is the namespace the runtime registers and the markdown
-- component fills: its `rows` lays body text out as line and spacer nodes.
local md = rb.ui.markdown

-- Bidirectional controls in text the card did not write show as code points.
local visible = require("rb.ui.visible")
local size = require("rb.ui.cards.size")
-- The model's `ask` card, drawn on this surface for the `model` kind.
local ask = require("rb.ui.cards.ask")

local M = {}

-- The dotted parts (`option.selected`, `field.label`, ...) cannot go in a
-- definition's `groups` (one word each), so the whole set — these and the
-- dotted ones — is declared by `rb.ui.hl.question`.
rb.ui.surface.define("question", {
  version = 1,
  groups = {
    "border", "title", "source", "body", "option", "field", "switch",
    "tab", "preview", "other", "note", "footer",
  },
  hooks = {
    render = { class = "card" },
    option = { class = "row" },
  },
  replace = true,
})

-- What the kind says on the card's top edge.
local KIND_TITLES = {
  trust = "Trust",
  grant = "Plugin grant",
  plugin = "Question",
  elicitation = "MCP server",
}

-- The card state of each question drawn, keyed by question id. Dropped when
-- the question closes (`hide`).
local states = {}

-- Every row the card ships goes through this, so text the card did not
-- write (a field's label, the daemon's refusal) shows its bidirectional
-- controls as code points wherever it lands.
local function span(text, style)
  local out = { text = visible(text) }
  if style then
    out.style = style
  end
  return out
end

local function row(spans, style)
  local out = { kind = "line", spans = spans }
  if style then
    out.style = style
  end
  return out
end

local function blank_row()
  return { kind = "spacer", height = 1 }
end

-- What a field holds before the user changes it: its default as text.
local function initial_text(field)
  local default = field.default
  if default == nil then
    return field.type == "boolean" and "false" or ""
  end
  if type(default) == "boolean" then
    return default and "true" or "false"
  end
  return tostring(default)
end

-- The state a question starts with: the form's fields at their defaults,
-- the focus on the first field, else on the default answer — a stray Enter
-- changes nothing.
local function fresh_state(vm)
  local values = {}
  local fields = vm.fields or {}
  for _, field in ipairs(fields) do
    values[field.name] = initial_text(field)
  end
  local selected = 1
  if #fields == 0 then
    for at, option in ipairs(vm.options or {}) do
      if option.id == vm.default then
        selected = at
      end
    end
  end
  return {
    rev = 1,
    waiting = 1,
    answered = false,
    refusal = nil,
    ui = {
      tab = nil,
      selected = selected,
      checked = {},
      other_text = "",
      note = "",
      values = values,
      cursors = {},
      errors = {},
      refusal = nil,
      answered = false,
      scroll = 0,
    },
  }
end

local function state_of(vm)
  local state = states[vm.id]
  if state == nil then
    state = fresh_state(vm)
    states[vm.id] = state
  end
  return state
end

local function bump(state)
  state.rev = state.rev + 1
end

-- The `show`, `update` or `hide` function of a replacement installed over
-- the question surface, when one was.
local function replacement(what)
  local spec = rb.ui.surface.get("question")
  local held = spec and spec.replacement_fns
  local fn = held and held[what]
  if type(fn) == "function" then
    return fn
  end
  return nil
end

-- Fold the facts Rust owns into the state — how many questions wait,
-- whether an answer went out, why one was refused — so the surface cache
-- sees them change (the revision moves with them). Whether anything did.
local function mirror(state, ctx)
  local changed = false
  if state.waiting ~= ctx.waiting then
    state.waiting = ctx.waiting
    changed = true
  end
  if state.answered ~= ctx.answered then
    state.answered = ctx.answered
    state.ui.answered = ctx.answered
    changed = true
  end
  if state.refusal ~= ctx.refusal then
    state.refusal = ctx.refusal
    state.ui.refusal = ctx.refusal
    changed = true
  end
  if changed then
    bump(state)
  end
  return changed
end

-- The `{ show, update, hide }` a replacement asked to hear from, told.
local function notify(what, ...)
  local fn = replacement(what)
  if fn then
    pcall(fn, ...)
  end
end

-- Step a boolean or choice field through its values.
local function step_value(values, field, forward)
  local current = values[field.name] or ""
  if field.type == "boolean" then
    values[field.name] = current == "true" and "false" or "true"
    return
  end
  local list = field.values or {}
  if #list == 0 then
    return
  end
  local at
  for i, value in ipairs(list) do
    if value == current then
      at = i
    end
  end
  if at == nil then
    values[field.name] = list[1]
  elseif forward then
    values[field.name] = list[at % #list + 1]
  else
    values[field.name] = list[(at - 2) % #list + 1]
  end
end

-- The form's values as the answer carries them, or the field that is not
-- right and why: `at` (1-based into the fields) and the message.
local function form_values(vm, values)
  local out = {}
  for at, field in ipairs(vm.fields or {}) do
    local text = (values[field.name] or ""):match("^%s*(.-)%s*$")
    local label = field.title or field.name
    if text == "" then
      if field.required then
        return nil, at, label .. " is required"
      end
    elseif field.type == "boolean" then
      out[field.name] = text == "true"
    elseif field.type == "integer" then
      local n = tonumber(text)
      if math.type(n) ~= "integer" then
        return nil, at, label .. " takes a whole number"
      end
      out[field.name] = n
    elseif field.type == "number" then
      local n = tonumber(text)
      if n == nil or n ~= n or n == math.huge or n == -math.huge then
        return nil, at, label .. " takes a number"
      end
      out[field.name] = n
    else
      out[field.name] = text
    end
  end
  return out
end

-- What an answer call came back with: the string "answered", or the reason
-- kept on the card.
local function noted(state, ok, err)
  if ok then
    state.ui.errors = {}
  else
    state.ui.errors = { err or "the answer was refused" }
  end
  bump(state)
  return ok and "answered" or nil
end

-- Answer with `option`, sending the form's values when the option submits
-- them. A form that is not right keeps the card, its field named in focus.
local function submit(vm, state, option)
  if not option.submits then
    local ok, err = rb.ui.question.answer(vm.id, { choice = option.id })
    return noted(state, ok, err)
  end
  local values, at, why = form_values(vm, state.ui.values)
  if values == nil then
    state.ui.errors = { why }
    state.ui.selected = at
    bump(state)
    return nil
  end
  local ok, err = rb.ui.question.answer(vm.id, { choice = option.id, values = values })
  return noted(state, ok, err)
end

-- The option row the card ships: the pointer, the number, the label, and
-- the star on the answer a run with nobody to ask picks.
local function builtin_option(option, ctx)
  local style = option.selected
    and "ui.question.option.selected"
    or "ui.question.option"
  local spans = {
    span(option.selected and "› " or "  ", style),
    span(option.number .. ".", "ui.question.option.number"),
    span(" " .. option.label, style),
  }
  if option.recommended then
    spans[#spans + 1] =
      span(" " .. ctx.opts.glyphs.recommended, "ui.question.option.recommended")
  end
  return row(spans)
end

-- One field's row: the label, then the value as the field's kind shows it.
-- The value of the field in focus carries the cursor.
local function field_row(vm, field, at, glyphs, room)
  local ui = vm.ui
  local focused = ui.selected == at
  local label = field.title or field.name
  local text = ui.values[field.name] or ""
  local value_style = focused
    and "ui.question.option.selected"
    or "ui.question.field.value"
  local spans = {
    span(label .. (field.required and "*" or "") .. ": ", "ui.question.field.label"),
  }
  if field.type == "boolean" then
    local on = text == "true"
    spans[#spans + 1] = span(
      on and glyphs.check_on or glyphs.check_off,
      on and "ui.question.switch.on" or "ui.question.switch.off")
  elseif field.type == "choice" then
    local values, labels = field.values or {}, field.labels or {}
    local shown = "choose"
    for i, value in ipairs(values) do
      if value == text then
        shown = labels[i] or value
      end
    end
    spans[#spans + 1] = span("< " .. shown .. " >", value_style)
  else
    local available = math.max(1, room - rb.ui.text.width(spans[1].text))
    if focused then
      local pos = ui.cursors[field.name] or #text
      local before = visible(text:sub(1, pos))
      local after = visible(text:sub(pos + 1))
      -- Keep the caret on screen even for a long prefilled answer.
      local left = math.max(1, available - 1 - math.min(8, rb.ui.text.width(after)))
      before = rb.ui.text.ellipsize(before, left, true)
      spans[#spans + 1] = span(before, value_style)
      spans[#spans + 1] = { text = "▏", style = value_style, caret = true }
      local right = available - 1 - rb.ui.text.width(before)
      if right > 0 then
        spans[#spans + 1] = span(rb.ui.text.ellipsize(after, right), value_style)
      end
    else
      spans[#spans + 1] = span(rb.ui.text.ellipsize(visible(text), available), value_style)
    end
  end
  return row(spans)
end

-- The card the module ships: the kind on the top edge, the question's own
-- title and who asks, the body (markdown, the one part that scrolls), the
-- form's fields, the options through their row hook, and the hints on the
-- bottom edge. `extra` carries the screen's height and how many questions
-- wait, which the hook wrapper's `ctx` does not.
local function builtin_card(vm, ctx, extra)
  local opts = ctx.opts
  local ui = vm.ui
  local width = size.width(opts.width, ctx.width)
  local room = math.max(1, width - 4)
  local fields = vm.fields or {}
  local children = {}

  local title_spans = { span(vm.title, "ui.question.title+bold") }
  if extra.waiting > 1 then
    title_spans[#title_spans + 1] =
      span("  (1 of " .. extra.waiting .. ")", "ui.question.source")
  end
  children[#children + 1] = row(title_spans)
  if vm.source then
    children[#children + 1] = row({ span(vm.source, "ui.question.source") })
  end

  -- What stays in view whatever the body's length: the fields, the options,
  -- the link, the errors. A blank keeps them off the body's last row.
  local tail = { blank_row() }
  for at, field in ipairs(fields) do
    tail[#tail + 1] = field_row(vm, field, at, opts.glyphs, room)
    if field.description and ui.selected == at then
      tail[#tail + 1] = row({ span("  " .. field.description, "ui.question.source") })
    end
  end
  local base = #fields
  for at, option in ipairs(vm.options or {}) do
    local held = {
      v = 1,
      kind = vm.kind,
      id = option.id,
      label = option.label,
      submits = option.submits == true,
      number = at,
      selected = ui.selected == base + at,
      recommended = option.id == vm.default,
    }
    local drawn = rb.ui.hook.call(
      "question.option", option.id, held, builtin_option, room)
    if type(drawn) == "string" then
      drawn = { kind = "text", text = drawn, style = "ui.question.option" }
    end
    if drawn ~= nil and drawn ~= false then
      tail[#tail + 1] = drawn
    end
  end
  if vm.url then
    tail[#tail + 1] = blank_row()
    tail[#tail + 1] = row({ span(vm.url, "ui.accent") })
  end
  for _, err in ipairs(ui.errors or {}) do
    tail[#tail + 1] = row({ span(err, "ui.question.field.error") })
  end
  if ui.refusal then
    tail[#tail + 1] = row({ span(ui.refusal, "ui.question.field.error") })
  end

  -- The body takes what room is left, and scrolls.
  local body_rows = vm.body ~= "" and md.rows(visible(vm.body), room) or {}
  local max_height = math.max(4, extra.height - 2)
  local body_room = math.max(1, max_height - (#children + #tail + 1) - 2)
  if #body_rows > 0 then
    local scroll = math.min(ui.scroll or 0, math.max(0, #body_rows - body_room))
    local last = math.min(#body_rows, scroll + body_room)
    children[#children + 1] = blank_row()
    for i = scroll + 1, last do
      children[#children + 1] = body_rows[i]
    end
    if #body_rows > body_room then
      children[#children + 1] = row({
        span(string.format("PgUp/PgDn %d/%d", last, #body_rows), "ui.question.source"),
      })
    end
  end
  for i = 1, #tail do
    children[#children + 1] = tail[i]
  end

  local footer
  if ui.answered then
    footer = "Answer sent"
  else
    footer = opts.text.submit .. " · " .. opts.text.decline
  end

  return {
    kind = "card",
    border = opts.border,
    style = "ui.question.border",
    title = KIND_TITLES[vm.kind] or "Question",
    title_style = "ui.question.title",
    footer = footer,
    footer_style = "ui.question.footer",
    padding = { 0, 1, 0, 1 },
    children = children,
  }
end

---Draw the card of the question in front.
---
---`ctx` is what Rust knows: `width` and `height` of the screen, `waiting`
---(how many questions wait), `answered` (an answer went out and the card
---waits for the close) and `refusal` (why the daemon refused one). Returns
---the float node the card paints at (a replacement may return its own
---float, which goes out as it came), `false` when nothing should draw, or
---nil when the card could not draw — Rust's minimal card takes over.
---@param vm table The view-model, dressed with `ui` and `_rev`.
---@param ctx table
---@return table|boolean|nil
function M.render(vm, ctx)
  if vm.kind == "model" then
    return ask.render(vm, ctx)
  end
  local state = state_of(vm)
  local changed = mirror(state, ctx)
  vm.ui = state.ui
  vm._rev = state.rev
  local extra = { height = ctx.height, waiting = ctx.waiting }
  local function builtin(bvm, bctx)
    return builtin_card(bvm, bctx, extra)
  end
  local node = rb.ui.hook.call("question.render", vm.kind, vm, builtin, ctx.width)
  if changed then
    notify("update", vm)
  end
  if node == nil or node == false then
    return node
  end
  if type(node) == "table" and node.kind == "float" then
    return node
  end
  local width = size.width(rb.ui.surface.opt("question", "width", vm), ctx.width)
  local ok, height = pcall(rb.ui.renderer.height, node, width)
  if not ok then
    return nil
  end
  return {
    kind = "float",
    anchor = "center",
    width = width,
    height = math.min(height, ctx.height),
    clear = true,
    child = node,
  }
end

-- Byte positions between whole graphemes, so backspace never splits
-- a multi-byte character or leaves half of a combined glyph.
local function edit_field(ui, name, key)
  local text = ui.values[name] or ""
  local pos = ui.cursors[name] or #text
  local before, after = text:sub(1, pos), text:sub(pos + 1)
  if key == "home" then
    pos = 0
  elseif key == "end" then
    pos = #text
  elseif key == "backspace" or key == "left" then
    local glyphs = rb.ui.text.graphemes(before)
    pos = pos - #(glyphs[#glyphs] or "")
    if key == "backspace" then text = before:sub(1, pos) .. after end
  elseif key == "delete" or key == "right" then
    local size = #(rb.ui.text.graphemes(after)[1] or "")
    if key == "delete" then
      text = before .. after:sub(size + 1)
    else
      pos = pos + size
    end
  elseif key == "space" or utf8.len(key) == 1 then
    local input = key == "space" and " " or key
    text, pos = before .. input .. after, pos + #input
  else
    return false
  end
  ui.cursors[name], ui.values[name] = pos, text
  return true
end

-- One key against the card's state: the form's fields first, then the
-- options, one row list.
local function take_key(vm, state, key)
  local ui = state.ui
  local fields, options = vm.fields or {}, vm.options or {}
  local rows = #fields + #options
  local at = math.min(ui.selected, math.max(rows, 1))
  local field = at <= #fields and fields[at] or nil
  local option = at > #fields and options[at - #fields] or nil
  local k = key.key

  if k == "esc" then
    local ok, err = rb.ui.question.decline(vm.id)
    return noted(state, ok, err)
  end
  if key.ctrl or key.alt then
    return nil
  end
  local function moved()
    bump(state)
  end
  if k == "tab" or k == "down" then
    ui.selected = at % rows + 1
    moved()
  elseif k == "backtab" or k == "up" then
    ui.selected = (at - 2) % rows + 1
    moved()
  elseif k == "pagedown" then
    ui.scroll = (ui.scroll or 0) + 5
    moved()
  elseif k == "pageup" then
    ui.scroll = math.max(0, (ui.scroll or 0) - 5)
    moved()
  elseif k == "enter" then
    if option then
      return submit(vm, state, option)
    end
    -- Enter on a field moves on, like Tab but without wrapping past the
    -- end: the options are a keystroke away.
    ui.selected = at + 1
    moved()
  elseif (k == "left" or k == "right" or k == "space")
      and field ~= nil
      and (field.type == "boolean" or field.type == "choice")
  then
    step_value(ui.values, field, k ~= "left")
    ui.errors = {}
    moved()
  elseif k == "space" and option then
    return submit(vm, state, option)
  elseif k == "left" and option and at > #fields then
    ui.selected = at - 1
    moved()
  elseif k == "right" and option and at < rows then
    ui.selected = at + 1
    moved()
  elseif field and field.type ~= "boolean" and field.type ~= "choice"
      and edit_field(ui, field.name, k) then
    ui.errors = {}
    moved()
  elseif #k == 1 and k >= "1" and k <= "9" then
    local picked = options[tonumber(k)]
    if picked then
      return submit(vm, state, picked)
    end
    return nil
  end
  return nil
end

---Take one key for the question in front.
---
---`key` is the chord (`key` names it: `"enter"`, `"esc"`, `"tab"`, `"up"`,
---`"space"`, a character, ...; `ctrl`, `alt` and `shift` say the rest).
---Returns the string `"answered"` when an answer went out, nil when the key
---changed the card or was nothing the card takes. An error is Rust's to
---handle: its minimal card takes the keys.
---@param vm table The view-model of the question.
---@param key table
---@return string?
function M.key(vm, key)
  if vm.kind == "model" then
    return ask.key(vm, key)
  end
  local state = state_of(vm)
  local before = state.rev
  local out = take_key(vm, state, key)
  if state.rev ~= before then
    notify("update", vm)
  end
  return out
end

---The revision of the card of question `id`: what moves when a key or a
---mirrored fact changes what the card shows, `0` before it was drawn. Rust
---keeps the card it drew while this and what it was drawn from stand.
---@param id string
---@return integer
function M.rev(id)
  local state = states[id]
  return state and state.rev or ask.rev(id)
end

---The question `id` closed: its state goes, and a replacement that asked to
---know is told.
---@param id string
function M.hide(id)
  ask.hide(id)
  if states[id] == nil then
    return
  end
  states[id] = nil
  notify("hide", id)
end

return M
