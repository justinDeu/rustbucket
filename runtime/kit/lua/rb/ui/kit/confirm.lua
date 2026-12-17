-- Confirm: a message over a row of choices, as Neovim's `confirm()`. A `&`
-- in a choice marks its hotkey (`"&Yes"` is `y`, `"&&"` is a plain `&`).
-- The hotkey picks the choice at once, in either case. Left and Right (and
-- `h`, `l`, Tab) move between the choices and Enter picks the one under the
-- cursor, which starts on `default`.
--
--   local c = rb.ui.kit.Confirm.new({
--     message = "Delete the branch?",
--     choices = { "&Delete", "&Keep" },
--     default = 2,
--   })
--   c:on("choose", function(_, index, label, ctx) end)
--
-- `rb.ui.confirm(opts, on_choice)` opens one in a dialog window.

local Component = require("rb.ui.kit.class").Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.ConfirmChoice
---@field label string The text without the `&`.
---@field key string? The hotkey: lower case for an ASCII letter, else the character as written.
---@field at integer? Where the hotkey is in `label`, in bytes.

---@class rb.ui.kit.ConfirmOpts
---@field message? string|(string|{ text: string, style?: string })[] The question: a string, or lines with a style each.
---@field choices? string[] Default `{ "&Yes", "&No" }`.
---@field layout? "row"|"column" A column shows one clickable choice per row with bracketed hotkeys.
---@field cancel? string Label for an additional Esc button.
---@field default? integer|false The choice Enter picks at first. Default 1; `false` or 0 starts on none, so Enter does nothing until a choice is selected.
---@field styles? { message?: string, button?: string, selected?: string, key?: string, selected_key?: string }

---@class rb.ui.kit.Confirm: rb.ui.kit.Component
---@field index integer The choice under the cursor, 0 for none.
---@field chosen integer? The choice that was picked.
local Confirm = Component:extend("Confirm")

---The label and hotkey of a choice string.
---@param choice string
---@return rb.ui.kit.ConfirmChoice
function Confirm.parse(choice)
  local label, key, at = {}, nil, nil
  local i, n = 1, #choice
  while i <= n do
    local c = choice:sub(i, i)
    if c == "&" and i < n then
      -- The character after the `&`, whole when it is UTF-8.
      local char = choice:match("^[%z\1-\127\194-\244][\128-\191]*", i + 1)
      if char == "&" then
        label[#label + 1] = "&"
      elseif not key then
        -- Only ASCII letters change case: `string.lower` works on bytes.
        key = #char == 1 and char:lower() or char
        at = #table.concat(label) + 1
        label[#label + 1] = char
      else
        label[#label + 1] = char
      end
      i = i + 1 + #char
    else
      label[#label + 1] = c
      i = i + 1
    end
  end
  return { label = table.concat(label), key = key, at = at }
end

---@param opts rb.ui.kit.ConfirmOpts?
function Confirm:init(opts)
  Confirm.super.init(self, opts)
  self:set_choices(self.opts.choices or { "&Yes", "&No" }, self.opts.default)
  self.chosen = nil
end

---Replace the choices.
---@param choices string[]
---@param default integer|false|nil
function Confirm:set_choices(choices, default)
  self._choices = {}
  for i, choice in ipairs(choices) do
    self._choices[i] = Confirm.parse(choice)
  end
  self._cancel_index = self.opts.cancel and #self._choices + 1
  if self._cancel_index then
    self._choices[self._cancel_index] = { label = self.opts.cancel }
  end
  if default == nil then
    default = 1
  end
  self.index = (default and self._choices[default]) and default or 0
  self:redraw()
end

---The parsed choices.
---@return rb.ui.kit.ConfirmChoice[]
function Confirm:choices()
  return self._choices
end

---Pick choice `index`: emits `choose` with the index, its label and `ctx`,
---and returns the command result a handler returned.
---@param index integer
---@param ctx table?
---@return table? result
function Confirm:choose(index, ctx)
  local choice = self._choices[index]
  if not choice then
    return nil
  end
  self.index = index
  self.chosen = index
  return self:emit("choose", index, choice.label, ctx)
end

---Move the cursor `delta` choices, round the ends.
---@param delta integer
function Confirm:move(delta)
  local n = #self._choices
  if n == 0 then
    return
  end
  if self.index == 0 then
    self.index = delta > 0 and 1 or n
  else
    self.index = (self.index - 1 + delta) % n + 1
  end
  self:redraw()
end

Confirm.ACTIONS = {
  next = function(self) self:move(1) end,
  prev = function(self) self:move(-1) end,
  submit = function(self, ctx)
    if self.index == 0 then
      return true
    end
    return self:choose(self.index, ctx) or true
  end,
}

---The hotkeys and the moves. A hotkey goes in both cases.
---@return table<string, any>
function Confirm:keys()
  local out = {
    ["<Left>"] = "prev",
    ["<Right>"] = "next",
    h = "prev",
    l = "next",
    ["<Tab>"] = "next",
    ["<S-Tab>"] = "prev",
    ["<CR>"] = "submit",
  }
  if self.opts.layout == "column" then
    out["<Up>"] = "prev"
    out["<Down>"] = "next"
  end
  for index, choice in ipairs(self._choices) do
    if choice.key then
      local function pick(ctx)
        return self:choose(index, ctx)
      end
      out[choice.key] = pick
      local upper = #choice.key == 1 and choice.key:upper() or choice.key
      if upper ~= choice.key then
        out[upper] = pick
      end
    end
  end
  return out
end

-- The message as lines at `width`.
function Confirm:_message_lines(width)
  local message = self.opts.message
  local style = self:style("message", "ui.normal")
  local lines = {}
  if message == nil then
    return lines
  end
  if type(message) == "string" then
    message = { message }
  end
  for _, part in ipairs(message) do
    local s, st
    if type(part) == "table" then
      s, st = part.text or "", part.style or style
    else
      s, st = tostring(part), style
    end
    for _, line in ipairs(text.wrap({ { text = s, style = st } }, width)) do
      lines[#lines + 1] = line
    end
  end
  return lines
end

---The row of choices: each a button, the selected one lit, the hotkey in
---the key style.
---@return rb.ui.kit.Line
function Confirm:buttons()
  return self:_button_lines(math.huge, true)[1]
end

-- Keep each choice together. A narrow dialog must still show the way
-- out, even when the choices need more than one row.
function Confirm:_button_lines(width, single_row)
  local column = self.opts.layout == "column"
  local line = text.line()
  local rows = { line }
  for index, choice in ipairs(self._choices) do
    local hint = ""
    if index == self._cancel_index then
      hint = "[Esc] "
    elseif column and choice.key then
      hint = "[" .. choice.key:upper() .. "] "
    end
    if index > 1 then
      if (column and not single_row) or line:width() + 4 + text.width(hint .. choice.label) > width then
        line = text.line()
        rows[#rows + 1] = line
      else
        line:append("  ")
      end
    end
    local selected = index == self.index
    local base = selected and self:style("selected", "ui.list.selected")
      or self:style("button", column and "ui.normal" or "ui.muted")
    local key_style = selected and self:style("selected_key", "ui.list.marker") or self:style("key", "ui.key")
    line:append(" ", base)
    if hint ~= "" then
      line:append(hint, key_style)
      line:append(choice.label, base)
    elseif choice.at then
      local before = choice.label:sub(1, choice.at - 1)
      local rest = choice.label:sub(choice.at)
      local char = rest:match("^[%z\1-\127\194-\244][\128-\191]*") or rest:sub(1, 1)
      if before ~= "" then
        line:append(before, base)
      end
      line:append(char, key_style)
      if #rest > #char then
        line:append(rest:sub(#char + 1), base)
      end
    else
      line:append(choice.label, base)
    end
    line:append(" ", base)
  end
  return rows
end

---The width the message and the buttons want on one line each, in cells.
---@return integer
function Confirm:preferred_width()
  local widest = 0
  for _, row in ipairs(self:_button_lines(math.huge)) do
    widest = math.max(widest, row:width())
  end
  local message = self.opts.message
  if type(message) == "string" then
    message = { message }
  end
  for _, part in ipairs(message or {}) do
    local s = type(part) == "table" and (part.text or "") or tostring(part)
    for row in (s .. "\n"):gmatch("([^\n]*)\n") do
      widest = math.max(widest, text.width(row))
    end
  end
  return widest
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function Confirm:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local lines = self:_message_lines(width)
  if #lines > 0 then
    lines[#lines + 1] = text.line("")
  end
  for index, row in ipairs(self:_button_lines(width)) do
    local parts = row:width() <= width and { row } or text.wrap(row.spans, width)
    for _, part in ipairs(parts) do
      if self.opts.layout == "column" then
        -- Every wrapped row belongs to the same choice. The host tracks
        -- the painted cells, including after a resize.
        part.id = "choice:" .. index
      end
      lines[#lines + 1] = part
    end
  end
  return text.stack(lines)
end

---@class rb.ui.ConfirmOpts: rb.ui.kit.ConfirmOpts
---@field title? string
---@field width? integer Outer width in cells. Default: the message's, 36 to 76.
---@field win? rb.ui.kit.WinOpts More fields for the window.

---What `rb.ui.confirm` does: a dialog with a Confirm in it. `on_choice`
---gets the index of the choice and `ctx` (`ctx.ipc`, `ctx.session_id`), or
---nil when the window closed without one (Esc, Ctrl-c). What it returns for a
---choice is a command result, as a key function's. Returns the window.
---@param opts rb.ui.ConfirmOpts
---@param on_choice fun(index: integer?, ctx: table): table?
---@return rb.ui.kit.Win
function Confirm.open(opts, on_choice)
  if type(opts) ~= "table" then
    error("rb.ui.confirm: opts must be a table", 2)
  end
  if on_choice ~= nil and type(on_choice) ~= "function" then
    error("rb.ui.confirm: on_choice must be a function", 2)
  end
  local Win = require("rb.ui.kit.win")
  local styles = require("rb.ui.kit.styles")
  local confirm = Confirm.new({
    message = opts.message,
    choices = opts.choices,
    layout = opts.layout,
    cancel = opts.cancel,
    default = opts.default,
    styles = opts.styles,
  })
  local width = opts.width
  if not width then
    local want = confirm:preferred_width()
    if opts.title then
      want = math.max(want, text.width(opts.title) + 4)
    end
    width = math.max(36, math.min(76, want + 4))
  end
  local spec = {
    style = "dialog",
    title = opts.title,
    width = width,
    child = confirm,
    default_keys = false,
    zindex = styles.zindex(),
    -- It shows no session state: render on a key, a resize or redraw().
    redraw = "manual",
  }
  if opts.layout == "column" then
    spec.on_click = function(ctx, event)
      local index = tonumber((event.node_id or ""):match("^choice:(%d+)$"))
      if index then
        return confirm:choose(index, ctx)
      end
    end
  end
  for key, value in pairs(opts.win or {}) do
    spec[key] = value
  end
  local win = Win.new(spec)
  confirm:on("choose", function(_, index, _, ctx)
    win:unmount()
    if on_choice then
      if index == confirm._cancel_index then
        index = nil
      end
      local result = on_choice(index, ctx)
      return type(result) == "table" and result or false
    end
    return false
  end)
  win:on("close", function(_, ctx)
    if confirm.chosen == nil and on_choice then
      on_choice(nil, ctx)
    end
  end)
  return win:mount()
end

return Confirm
