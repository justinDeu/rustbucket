-- The model's `ask` card: the structured questions the daemon's `ask` tool
-- raises, one tab per item plus a review tab of the whole answer.
-- `rb.ui.cards.question` sends kind `model` here; the surface is the
-- question surface's (`question.render` keyed `model` decorates the whole
-- card through `ctx.default()`, `question.option` keyed by the ITEM TYPE
-- restyles one option row — ask options have no ids — and
-- `rb.ui.replace("question", ...)` takes the card over).
--
-- The card's own state is `vm.ui`, `_rev` bumped on every change so the
-- surface cache never replays a stale card: `tab` (the item in focus, or
-- the review tab after the last), `selected` (the row in focus per item,
-- the Other row last), `checked` (the checked rows of a multi, the Other
-- row included as index n+1), `other_text` and `note` (per item), `values`
-- (the text of a text item, the boolean of a confirm), `errors` (per
-- item), `editing` (which input holds the keys: nil, "other", "note" or
-- "text") and the scrolls of the question and the preview. An item is
-- answered when its answer follows from that state — a select by the row
-- in focus (the recommended one to start), a multi by what is checked, a
-- confirm by y or n, a text by what is typed — and its tab carries the
-- done mark for it.
--
-- Keys, the kit and Neovim way: Tab and Shift-Tab move between the tabs,
-- the arrows and j/k the rows, a digit picks a numbered option, Space
-- accepts a select row, toggles a multi row or flips a confirm switch,
-- Enter accepts an item and moves on (from the last item, or the review
-- tab, it submits every answer), y and n answer a confirm, n on a list
-- item opens the note, Esc declines once no input holds the keys — an
-- input's Esc only leaves it. The answer is built in the ask-core shape —
-- one entry per item in order, `answer` of the item's type, `other` and
-- `note` where they go — and sent through `rb.ui.question.answer`; a
-- refusal keeps the card, its text under the tab bar.

-- `rb.ui.markdown` is the namespace the runtime registers and the markdown
-- component fills: its `rows` lays body text out as line and spacer nodes.
local md = rb.ui.markdown

local kit = require("rb.ui.cards.ask.kit")
local visible = require("rb.ui.visible")
local size = require("rb.ui.cards.size")
local select_item = require("rb.ui.cards.ask.select")
local multi_item = require("rb.ui.cards.ask.multi")
local confirm_item = require("rb.ui.cards.ask.confirm")
local text_item = require("rb.ui.cards.ask.text")
local review_tab = require("rb.ui.cards.ask.review")
local preview = require("rb.ui.cards.ask.preview")

-- The most rows the item's question draws before it scrolls.
local QUESTION_ROWS = 8

local M = {}

-- The card state of each ask drawn, keyed by question id. Dropped when the
-- question closes (`hide`).
local states = {}

-- The row an item's list starts on: the recommended option when there is
-- one, else the first. It is not answered for the user; a select item is
-- answered by whatever row is in focus when the answer goes out.
local function start_row(item)
  for at, option in ipairs(item.options or {}) do
    if option.recommended then
      return at
    end
  end
  return 1
end

-- The state an ask starts with: the recommended row in focus, everything
-- else empty, the keys on a text item's input.
local function fresh_state(vm)
  local ui = {
    tab = 1,
    selected = {},
    checked = {},
    other_text = {},
    note = {},
    values = {},
    errors = {},
    refusal = nil,
    editing = nil,
    scroll = 0,
    preview_scroll = 0,
  }
  for at, item in ipairs(vm.items or {}) do
    local is_list = item.type == "select" or item.type == "multi"
    ui.selected[at] = is_list and start_row(item) or 1
    ui.checked[at] = {}
    ui.other_text[at] = ""
    ui.note[at] = ""
    -- A confirm starts unset (nil, not ""); every other item starts empty.
    if item.type ~= "confirm" then
      ui.values[at] = ""
    end
    ui.errors[at] = nil
  end
  if (vm.items or {})[1] ~= nil and vm.items[1].type == "text" then
    ui.editing = "text"
  end
  return {
    rev = 1,
    waiting = 1,
    sent = false,
    refusal = nil,
    ui = ui,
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

local function notify(what, ...)
  local fn = replacement(what)
  if fn then
    pcall(fn, ...)
  end
end

-- The item a refusal names, when it names one: the engine writes
-- `answer <at> (<header>)`, 0-based. The card jumps to it.
local function named_tab(vm, message)
  local at = tonumber(message and message:match("answer (%d+) %b()"))
  if at == nil then
    return nil
  end
  return math.max(1, math.min(#vm.items, at + 1))
end

-- Fold the facts Rust owns into the state — how many questions wait,
-- whether an answer went out, why one was refused — so the surface cache
-- sees them change (the revision moves with them).
local function mirror(vm, state, ctx)
  local changed = false
  local ui = state.ui
  if state.waiting ~= ctx.waiting then
    state.waiting = ctx.waiting
    changed = true
  end
  if state.sent ~= ctx.answered then
    state.sent = ctx.answered
    changed = true
  end
  if state.refusal ~= ctx.refusal then
    state.refusal = ctx.refusal
    ui.refusal = ctx.refusal
    if ctx.refusal ~= nil then
      local tab = named_tab(vm, ctx.refusal)
      if tab ~= nil and ui.tab ~= tab then
        ui.tab = tab
        ui.editing = vm.items[tab].type == "text" and "text" or nil
        ui.scroll = 0
        ui.preview_scroll = 0
      end
    end
    changed = true
  end
  if changed then
    kit.bump(state)
  end
  return changed
end

-- The answer entry of item `at` in the ask-core shape, or nil with the
-- reason the item has no answer as it stands. `answer` is a label
-- (select), a list of labels (multi), a boolean (confirm) or text; the
-- Other choice is the word `Other` with its text in `other`; a note rides
-- on any answer.
function M.entry_of(vm, ui, at)
  local item = vm.items[at]
  local options = item.options or {}
  local header = item.header
  local entry
  if item.type == "select" then
    local row = math.min(ui.selected[at] or 1, kit.rows_of(item))
    if item.allow_other and row > #options then
      local text = kit.trim(ui.other_text[at])
      if text == "" then
        return nil, header .. ": the Other choice needs its text"
      end
      entry = { answer = kit.OTHER, other = text }
    else
      local option = options[row]
      if option == nil then
        return nil, header .. ": pick one of the options"
      end
      entry = { answer = option.label }
    end
  elseif item.type == "multi" then
    local labels = {}
    for o, option in ipairs(options) do
      if ui.checked[at][o] then
        labels[#labels + 1] = option.label
      end
    end
    if item.allow_other and ui.checked[at][#options + 1] then
      local text = kit.trim(ui.other_text[at])
      if text == "" then
        return nil, header .. ": the Other choice needs its text"
      end
      labels[#labels + 1] = kit.OTHER
      entry = { answer = labels, other = text }
    else
      entry = { answer = labels }
    end
    if #entry.answer == 0 then
      return nil, header .. ": check at least one"
    end
  elseif item.type == "confirm" then
    local value = ui.values[at]
    if value == nil then
      return nil, header .. ": answer y or n"
    end
    entry = { answer = value }
  else
    local text = kit.trim(ui.values[at])
    if text == "" then
      return nil, header .. ": type an answer"
    end
    entry = { answer = text }
  end
  local note = kit.trim(ui.note[at])
  if note ~= "" then
    entry.note = note
  end
  return entry
end

-- The option that submits the answers, as the daemon's ask raises the
-- question: any option with `submits`.
local function submit_choice(vm)
  for _, option in ipairs(vm.options or {}) do
    if option.submits then
      return option.id
    end
  end
  return "submit"
end

-- What an answer call came back with: the string "answered", or the reason
-- kept on the card, under the tab bar.
function M.noted(state, ok, err)
  if not ok then
    state.ui.refusal = err or "the answer was refused"
    kit.bump(state)
  end
  return ok and "answered" or nil
end

-- Move to tab `tab` (1..n items, n+1 the review tab when there is more
-- than one item). A text item's input holds the keys at once.
function M.set_tab(vm, state, tab)
  local ui = state.ui
  local n = #vm.items
  local count = n > 1 and n + 1 or n
  if count < 1 then
    return
  end
  ui.tab = ((tab - 1) % count) + 1
  ui.editing = ui.tab <= n
    and vm.items[ui.tab].type == "text"
    and "text"
    or nil
  ui.scroll = 0
  ui.preview_scroll = 0
  kit.bump(state)
end

-- Send the whole answer, one entry per item in order. An item with no
-- answer keeps the card: it takes the focus and its reason shows under the
-- tab bar. Nothing is sent.
function M.submit(vm, state)
  local ui = state.ui
  ui.refusal = nil
  local answers = {}
  for at = 1, #vm.items do
    local entry, why = M.entry_of(vm, ui, at)
    if entry == nil then
      ui.errors[at] = why
      M.set_tab(vm, state, at)
      return nil
    end
    ui.errors[at] = nil
    answers[#answers + 1] = entry
  end
  ui.editing = nil
  local ok, err = rb.ui.question.answer(vm.id, {
    choice = submit_choice(vm),
    values = { answers = answers },
  })
  return M.noted(state, ok, err)
end

-- Accept item `at` as it stands and move on: the next tab, or the whole
-- answer at once from the last item. An item with no answer keeps the card
-- on its tab, its reason under the tab bar.
function M.move_on(vm, state, at)
  local ui = state.ui
  local entry, why = M.entry_of(vm, ui, at)
  if entry == nil then
    ui.errors[at] = why
    kit.bump(state)
    return nil
  end
  ui.errors[at] = nil
  if at >= #vm.items then
    return M.submit(vm, state)
  end
  M.set_tab(vm, state, at + 1)
  return nil
end

-- Send the default: what a run with nobody to ask picks, and what Esc
-- sends.
local function decline(vm, state)
  local ok, err = rb.ui.question.decline(vm.id)
  return M.noted(state, ok, err)
end

-- Page the question, or the preview when one shows.
function M.page(vm, state, forward)
  local ui = state.ui
  local item = ui.tab <= #vm.items and vm.items[ui.tab] or nil
  local step = forward and 5 or -5
  if item ~= nil and preview.text_of(item, ui.selected[ui.tab]) ~= nil then
    ui.preview_scroll = math.max(0, (ui.preview_scroll or 0) + step)
  else
    ui.scroll = math.max(0, (ui.scroll or 0) + step)
  end
  kit.bump(state)
end

-- The note input: one line under the list. Enter and Esc close it and
-- keep the text.
local function note_key(vm, state, key)
  local ui = state.ui
  local at = math.min(ui.tab, #vm.items)
  local k = key.key
  if k == "enter" or k == "esc" then
    ui.editing = nil
  elseif k == "backspace" then
    local text = ui.note[at] or ""
    ui.note[at] = text:sub(1, #text - 1)
  else
    local ch = kit.char_of(k, key)
    if ch == nil then
      return nil
    end
    ui.note[at] = (ui.note[at] or "") .. ch
  end
  kit.bump(state)
  return nil
end

-- The Other input on the Other row: Enter commits the text — for a select
-- that answers the item, for a multi it checks the row (empty text
-- unchecks it) — and Esc returns to the list keeping what was typed.
local function other_key(vm, state, key)
  local ui = state.ui
  local at = math.min(ui.tab, #vm.items)
  local item = vm.items[at]
  local other_row = #(item.options or {}) + 1
  local k = key.key
  if k == "enter" then
    ui.editing = nil
    if kit.trim(ui.other_text[at]) == "" then
      ui.checked[at][other_row] = nil
    elseif item.type == "select" then
      return M.move_on(vm, state, at)
    else
      ui.checked[at][other_row] = true
    end
  elseif k == "esc" then
    ui.editing = nil
  elseif k == "backspace" then
    local text = ui.other_text[at] or ""
    ui.other_text[at] = text:sub(1, #text - 1)
  else
    local ch = kit.char_of(k, key)
    if ch == nil then
      return nil
    end
    ui.other_text[at] = (ui.other_text[at] or "") .. ch
  end
  kit.bump(state)
  return nil
end

-- An item's key handler answered "done": accept the item and move on.
local function accepted(out, vm, state, at)
  if out == "done" then
    return M.move_on(vm, state, at)
  end
  return out
end

-- One key against the card's state. The inputs that hold the keys take it
-- first, then the tabs move, and the rest goes to the item in focus.
local function take_key(vm, state, key)
  local ui = state.ui
  local n = #vm.items
  local item = ui.tab <= n and vm.items[ui.tab] or nil
  local k = key.key

  if ui.editing == "note" then
    return note_key(vm, state, key)
  end
  if ui.editing == "other" then
    return other_key(vm, state, key)
  end
  -- The tabs move whatever item is in focus; a text input gives them up.
  -- A terminal hands Shift-Tab over as BackTab, and a chord that still
  -- carries the bit walks back the same way.
  if k == "tab" or k == "backtab" then
    local back = k == "backtab" or key.shift == true
    M.set_tab(vm, state, ui.tab + (back and -1 or 1))
    return nil
  end
  if item ~= nil and item.type == "text"
    and (ui.editing == "text" or k ~= "esc")
  then
    return accepted(text_item.key(vm, state, ui.tab, key), vm, state, ui.tab)
  end
  if k == "esc" then
    return decline(vm, state)
  end
  if key.ctrl or key.alt then
    -- Alt-Enter is a new line of a multiline text item.
    if item ~= nil and item.type == "text" and k == "enter" then
      return accepted(text_item.key(vm, state, ui.tab, key), vm, state, ui.tab)
    end
    return nil
  end
  if k == "pageup" or k == "pagedown" then
    M.page(vm, state, k == "pagedown")
  elseif item == nil then
    if k == "enter" then
      return M.submit(vm, state)
    end
  elseif k == "left" and item.type ~= "confirm" then
    M.set_tab(vm, state, ui.tab - 1)
  elseif k == "right" and item.type ~= "confirm" then
    M.set_tab(vm, state, ui.tab + 1)
  elseif item.type == "select" then
    return accepted(select_item.key(vm, state, ui.tab, key), vm, state, ui.tab)
  elseif item.type == "multi" then
    return accepted(multi_item.key(vm, state, ui.tab, key), vm, state, ui.tab)
  elseif item.type == "confirm" then
    return accepted(confirm_item.key(vm, state, ui.tab, key), vm, state, ui.tab)
  end
  return nil
end

-- The tab bar: one tab per item, a done mark on an answered one, the
-- review tab last. When the headers do not fit, the tab in focus and a
-- count stand in for the row.
local function tab_bar(vm, opts, room)
  local ui = vm.ui
  local items = vm.items
  local spans = {}
  local function sep()
    if #spans > 0 then
      spans[#spans + 1] = kit.span(" · ", "ui.question.tab")
    end
  end
  local function tab(header, active, done)
    sep()
    local style = active and "ui.question.tab.active"
      or (done and "ui.question.tab.done" or "ui.question.tab")
    local mark = done and not active and " ✓" or ""
    spans[#spans + 1] = kit.span(header .. mark, style)
  end
  local done_count = 0
  for at, item in ipairs(items) do
    local done = M.entry_of(vm, ui, at) ~= nil
    if done then
      done_count = done_count + 1
    end
    tab(item.header, at == ui.tab, done and opts.tabs.show_done ~= false)
  end
  if #items > 1 then
    tab("Review", ui.tab > #items, false)
  end
  local joined = {}
  for _, s in ipairs(spans) do
    joined[#joined + 1] = s.text
  end
  if #table.concat(joined) > room then
    local active = ui.tab <= #items and items[ui.tab].header or "Review"
    return kit.row({
      kit.span(active, "ui.question.tab.active"),
      kit.span(string.format("  %d/%d answered", done_count, #items), "ui.question.tab"),
    })
  end
  return kit.row(spans)
end

-- The note under a list: the label, the note as it is typed — wrapped, with
-- the cursor — or the hint that opens it. `room` is the columns it draws in.
function M.note_row(vm, ctx, at, room)
  local ui = vm.ui
  local text = ui.note[at] or ""
  local editing = ui.editing == "note"
  if text == "" and not editing then
    return kit.row({ kit.span("n " .. ctx.opts.text.note, "ui.question.note") })
  end
  return kit.stack(kit.input_rows(text, room, {
    prefix = ctx.opts.text.note .. ": ",
    style = "ui.question.note",
    cursor_style = "ui.question.option.selected",
    cursor = editing,
    max_rows = ctx.opts.input.max_rows,
  }))
end

-- The card the module ships: the title and who asks, the tab bar, the
-- reason under it when there is one, the item in focus (its question and
-- its rows) or the review tab, and the choice's preview beside or below.
local function builtin_card(vm, ctx, extra)
  local opts = ctx.opts
  local ui = vm.ui
  local items = vm.items
  local width = size.width(opts.width, ctx.width)
  local pad = opts.padding
  local room = math.max(1, width - 2 - 2 * pad.x)
  local at = ui.tab <= #items and ui.tab or nil
  local item = at and items[at] or nil

  local children = {}
  local title_spans = { kit.span(vm.title, "ui.question.title+bold") }
  if extra.waiting > 1 then
    title_spans[#title_spans + 1] =
      kit.span("  (1 of " .. extra.waiting .. ")", "ui.question.source")
  end
  children[#children + 1] = kit.row(title_spans)
  if vm.source then
    children[#children + 1] = kit.row({ kit.span(vm.source, "ui.question.source") })
  end
  local function push(list, node)
    if node ~= nil then
      list[#list + 1] = node
    end
  end
  push(children, kit.gap(opts.spacing))
  children[#children + 1] = tab_bar(vm, opts, room)
  local err = ui.refusal or (at ~= nil and ui.errors[at]) or nil
  if err then
    children[#children + 1] = kit.row({ kit.span(err, "ui.question.field.error") })
  end
  push(children, kit.gap(opts.spacing))

  -- The choice in focus's preview, and where it draws: beside the list on
  -- a screen wide enough, else below it.
  local preview_text = at ~= nil
    and preview.text_of(item, ui.selected[at]) or nil
  local beside = preview_text ~= nil
    and opts.preview.side ~= "below"
    and ctx.width >= opts.preview.min_width
  local list_room = beside and math.max(20, math.floor(room * 0.6)) or room

  local body = {}
  if at ~= nil then
    local qrows = item.question ~= "" and md.rows(visible(item.question), list_room) or {}
    local shown = math.min(#qrows, QUESTION_ROWS)
    local from = math.min(ui.scroll or 0, math.max(0, #qrows - shown)) + 1
    for i = from, math.min(#qrows, from + shown - 1) do
      body[#body + 1] = qrows[i]
    end
    if #qrows > shown then
      body[#body + 1] = kit.row({
        kit.span(
          string.format("PgUp/PgDn %d/%d", math.min(#qrows, from + shown - 1), #qrows),
          "ui.question.source"),
      })
    end
    if #qrows > 0 then
      push(body, kit.gap(opts.spacing))
    end
    local drawer = item.type == "select" and select_item.rows
      or item.type == "multi" and multi_item.rows
      or item.type == "confirm" and confirm_item.rows
      or text_item.rows
    for _, drawn in ipairs(drawer(vm, ctx, at, list_room)) do
      body[#body + 1] = drawn
    end
    -- A list item ends in its note row: the preview pane above carries the
    -- focused option's description when it has one.
    if item.type == "select" or item.type == "multi" then
      push(body, kit.gap(opts.spacing))
      body[#body + 1] = M.note_row(vm, ctx, at, list_room)
    end
  else
    for _, drawn in ipairs(review_tab.rows(vm, ctx, M.entry_of, list_room)) do
      body[#body + 1] = drawn
    end
  end

  if beside then
    local preview_room = math.max(10, room - list_room - 1)
    children[#children + 1] = {
      kind = "hstack",
      constraints = { "fixed:" .. list_room, "grow:1" },
      children = {
        { kind = "vstack", children = body },
        {
          kind = "vstack",
          children = preview.rows(preview_text, ctx, preview_room, ui),
        },
      },
    }
  else
    for _, drawn in ipairs(body) do
      children[#children + 1] = drawn
    end
    if preview_text ~= nil then
      children[#children + 1] = kit.blank_row()
      for _, drawn in ipairs(preview.rows(preview_text, ctx, room, ui)) do
        children[#children + 1] = drawn
      end
    end
  end

  local footer
  if extra.sent then
    footer = "Answer sent"
  elseif at ~= nil and (item.type == "select" or item.type == "multi") then
    footer = opts.text.submit .. " · n " .. opts.text.note .. " · " .. opts.text.decline
  else
    footer = opts.text.submit .. " · " .. opts.text.decline
  end

  return {
    kind = "card",
    border = opts.border,
    style = "ui.question.border",
    title = "Ask",
    title_style = "ui.question.title",
    footer = footer,
    footer_style = "ui.question.footer",
    padding = { pad.y, pad.x, pad.y, pad.x },
    children = children,
  }
end

---Draw the ask of the question in front.
---
---`ctx` is what Rust knows: `width` and `height` of the screen, `waiting`
---(how many questions wait), `answered` (an answer went out and the card
---waits for the close) and `refusal` (why the daemon refused one). Returns
---the float node the card paints at, `false` when nothing should draw, or
---nil when the card could not draw — Rust's minimal card takes over.
---@param vm table The view-model, dressed with `ui` and `_rev`.
---@param ctx table
---@return table|boolean|nil
function M.render(vm, ctx)
  local state = state_of(vm)
  local changed = mirror(vm, state, ctx)
  vm.ui = state.ui
  vm._rev = state.rev
  local extra = { height = ctx.height, waiting = ctx.waiting, sent = state.sent }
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
  height = size.height(height, rb.ui.surface.opt("question", "height", vm), ctx.height)
  return {
    kind = "float",
    anchor = "center",
    width = width,
    height = height,
    clear = true,
    child = node,
  }
end

---Take one key for the ask in front.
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
  local state = state_of(vm)
  local before = state.rev
  local out = take_key(vm, state, key)
  if state.rev ~= before then
    notify("update", vm)
  end
  return out
end

---The revision of the ask card of question `id`: what moves when a key or
---a mirrored fact changes what the card shows, `0` before it was drawn.
---@param id string
---@return integer
function M.rev(id)
  local state = states[id]
  return state and state.rev or 0
end

---The question `id` closed: the ask's state goes, and a replacement that
---asked to know is told.
---@param id string
function M.hide(id)
  if states[id] == nil then
    return
  end
  states[id] = nil
  notify("hide", id)
end

return M
