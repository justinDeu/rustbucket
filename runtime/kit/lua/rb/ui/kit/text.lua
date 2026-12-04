-- Text and lines for the kit: spans, a `Line` object, wrapping, rules,
-- key/value rows and badges. Every width is in terminal cells and comes from
-- `rb.ui.text` (Rust), so wide characters and emoji line up.

local M = {}

local function cells(s)
  return rb.ui.text.width(s)
end

---@alias rb.ui.kit.Span { text: string, style?: string }
---@alias rb.ui.kit.Spans (string|rb.ui.kit.Span)[]

---The display width of `s`, in cells.
---@param s string
---@return integer
function M.width(s)
  return cells(s)
end

---A span: `text` drawn in `style`.
---@param text string
---@param style string?
---@return rb.ui.kit.Span
function M.span(text, style)
  return { text = tostring(text), style = style }
end

---`s` cut to `width` cells, with `…` where text was left out. `from_start`
---cuts the front, so the end of a path stays.
---@param s string
---@param width integer
---@param from_start boolean?
---@return string
function M.ellipsize(s, width, from_start)
  if width <= 0 then
    return ""
  end
  return rb.ui.text.ellipsize(s, width, from_start)
end

---`s` padded with spaces to `width` cells: `align` is "left" (default),
---"right" or "center". Text wider than `width` is cut with `…`.
---@param s string
---@param width integer
---@param align ("left"|"right"|"center")?
---@return string
function M.pad(s, width, align)
  local w = cells(s)
  if w > width then
    s = M.ellipsize(s, width)
    w = cells(s)
  end
  local room = width - w
  if room <= 0 then
    return s
  end
  if align == "right" then
    return string.rep(" ", room) .. s
  elseif align == "center" then
    local left = room // 2
    return string.rep(" ", left) .. s .. string.rep(" ", room - left)
  end
  return s .. string.rep(" ", room)
end

local function as_span(part)
  if type(part) == "table" then
    return { text = tostring(part.text or ""), style = part.style }
  end
  return { text = tostring(part) }
end

---@class rb.ui.kit.Line
---@field kind "line"
---@field spans rb.ui.kit.Span[]
---@field align? "left"|"center"|"right"
---@field fill? string One cell repeated over the cells the spans leave.
---@field style? string
local Line = {}
Line.__index = Line

M.Line = Line

---A line of spans. It is a render node (`kind = "line"`) and has methods to
---build it up.
---@param spans (rb.ui.kit.Spans|string)?
---@param opts { align?: "left"|"center"|"right" }?
---@return rb.ui.kit.Line
function Line.new(spans, opts)
  local line = setmetatable({ kind = "line", spans = {} }, Line)
  if type(spans) == "string" then
    line.spans[1] = { text = spans }
  elseif type(spans) == "table" then
    for _, part in ipairs(spans) do
      line.spans[#line.spans + 1] = as_span(part)
    end
  end
  if opts and opts.align then
    line.align = opts.align
  end
  return line
end

---Add a span at the end.
---@param text string
---@param style string?
---@return rb.ui.kit.Line
function Line:append(text, style)
  self.spans[#self.spans + 1] = { text = tostring(text), style = style }
  return self
end

---The text of every span, joined.
---@return string
function Line:text()
  local parts = {}
  for i, span in ipairs(self.spans) do
    parts[i] = span.text
  end
  return table.concat(parts)
end

---The width in cells.
---@return integer
function Line:width()
  local total = 0
  for _, span in ipairs(self.spans) do
    total = total + cells(span.text)
  end
  return total
end

---The line cut to `width` cells, the last span that fits ending in `…`.
---Returns itself when it fits.
---@param width integer
---@return rb.ui.kit.Line
function Line:truncate(width)
  if self:width() <= width then
    return self
  end
  local out = Line.new(nil, { align = self.align })
  local left = width
  for _, span in ipairs(self.spans) do
    local w = cells(span.text)
    if w < left then
      out.spans[#out.spans + 1] = { text = span.text, style = span.style }
      left = left - w
    else
      if left > 0 then
        out.spans[#out.spans + 1] = { text = M.ellipsize(span.text, left), style = span.style }
      end
      break
    end
  end
  return out
end

---The line padded with spaces in `style` to `width` cells, or cut to it.
---@param width integer
---@param style string?
---@return rb.ui.kit.Line
function Line:pad(width, style)
  local line = self:truncate(width)
  local room = width - line:width()
  if room > 0 then
    line = line == self and Line.new(self.spans, { align = self.align }) or line
    line:append(string.rep(" ", room), style)
  end
  return line
end

---A line, as `Line.new`.
---@param spans (rb.ui.kit.Spans|string)?
---@param opts { align?: "left"|"center"|"right" }?
---@return rb.ui.kit.Line
function M.line(spans, opts)
  return Line.new(spans, opts)
end

---Whether `value` is a `Line`.
---@param value any
---@return boolean
function M.is_line(value)
  return getmetatable(value) == Line
end

---The rows `content` takes at `width`, each a `Line`. `content` is a string
---or a list of spans. `opts.hang` indents the rows that continue a line,
---`opts.mode` is "word" (default) or "char". Text breaks at line ends.
---@param content string|rb.ui.kit.Spans
---@param width integer
---@param opts { hang?: integer, mode?: "word"|"char" }?
---@return rb.ui.kit.Line[]
function M.wrap(content, width, opts)
  local spans = type(content) == "string" and { content } or content
  local rows = rb.ui.text.wrap(spans, math.max(1, width), opts)
  local out = {}
  for i, row in ipairs(rows) do
    local line = setmetatable({ kind = "line", spans = row }, Line)
    out[i] = line
  end
  if #out == 0 then
    out[1] = Line.new("")
  end
  return out
end

---A rule across `width` cells, with a label in it when `opts.text` is set:
---`── Title ───────`. `opts.align` places the label (default "left"),
---`opts.char` draws the rule (default `─`). With `width` nil the rule fills
---whatever width it is painted at (the line node's `fill`).
---@param width integer?
---@param opts { text?: string, align?: "left"|"center"|"right", char?: string, style?: string, text_style?: string }?
---@return rb.ui.kit.Line
function M.rule(width, opts)
  opts = opts or {}
  local char = opts.char or "─"
  local style = opts.style or "ui.rule"
  if width == nil then
    local line = setmetatable({ kind = "line", spans = {}, fill = char, style = style, align = opts.align }, Line)
    if opts.text and opts.text ~= "" then
      if opts.align ~= "center" and opts.align ~= "right" then
        line.spans[1] = { text = string.rep(char, 2), style = style }
      end
      line.spans[#line.spans + 1] = { text = " " .. opts.text .. " ", style = opts.text_style or "ui.title" }
      if opts.align == "right" then
        line.spans[#line.spans + 1] = { text = string.rep(char, 2), style = style }
      end
    end
    return line
  end
  local line = Line.new()
  if not opts.text or opts.text == "" or width < 6 then
    return line:append(string.rep(char, math.max(0, width)), style)
  end
  local label = " " .. M.ellipsize(opts.text, width - 4) .. " "
  local room = width - cells(label)
  local lead = 2
  if opts.align == "center" then
    lead = room // 2
  elseif opts.align == "right" then
    lead = room - 2
  end
  line:append(string.rep(char, lead), style)
  line:append(label, opts.text_style or "ui.title")
  line:append(string.rep(char, room - lead), style)
  return line
end

---A badge: `text` with a cell of room on each side, in `ui.badge.<level>`.
---@param text string|integer
---@param level ("ok"|"info"|"warn"|"err")?
---@return rb.ui.kit.Span
function M.badge(text, level)
  return { text = " " .. tostring(text) .. " ", style = "ui.badge." .. (level or "info") }
end

---@class rb.ui.kit.KvRow
---@field [1] string The key.
---@field [2] string|rb.ui.kit.Spans|rb.ui.kit.Line|nil The value. nil draws `—`.
---@field style? string The value's style when it is a string.
---@field key_style? string

---Key and value rows, the keys in a column: `{ { "model", "glm-5.3" }, ... }`.
---With `opts.width` a long value wraps under itself. Returns the lines.
---@param rows rb.ui.kit.KvRow[]
---@param opts { width?: integer, key_width?: integer, gap?: integer, key_style?: string, value_style?: string }?
---@return rb.ui.kit.Line[]
function M.kv_lines(rows, opts)
  opts = opts or {}
  local key_width = opts.key_width
  if not key_width then
    key_width = 0
    for _, row in ipairs(rows) do
      key_width = math.max(key_width, cells(row[1]))
    end
  end
  local gap = opts.gap or 2
  local indent = key_width + gap
  local out = {}
  for _, row in ipairs(rows) do
    local key = { text = M.pad(row[1], indent), style = row.key_style or opts.key_style or "ui.kv.key" }
    local value = row[2]
    local spans
    if value == nil then
      spans = { { text = "—", style = "ui.muted" } }
    elseif type(value) == "string" or type(value) == "number" then
      spans = { { text = tostring(value), style = row.style or opts.value_style or "ui.kv.value" } }
    else
      spans = {}
      for _, part in ipairs(value.spans or value) do
        spans[#spans + 1] = as_span(part)
      end
    end
    if opts.width and opts.width > indent then
      local first = true
      for _, line in ipairs(M.wrap(spans, opts.width - indent)) do
        table.insert(line.spans, 1, first and key or { text = string.rep(" ", indent) })
        out[#out + 1] = line
        first = false
      end
    else
      table.insert(spans, 1, key)
      out[#out + 1] = Line.new(spans)
    end
  end
  return out
end

---Key and value rows as one node: `kv_lines` stacked.
---@param rows rb.ui.kit.KvRow[]
---@param opts { width?: integer, key_width?: integer, gap?: integer, key_style?: string, value_style?: string }?
---@return table
function M.kv(rows, opts)
  return M.stack(M.kv_lines(rows, opts))
end

---Nodes one row high each, stacked: a `vstack` with a fixed row per node.
---@param lines table[]
---@return table
function M.stack(lines)
  local constraints = {}
  for i = 1, #lines do
    constraints[i] = "fixed:1"
  end
  return { kind = "vstack", children = lines, constraints = constraints }
end

return M
