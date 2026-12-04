-- Scroll: a viewport over rows. It builds nodes for the rows on screen only,
-- wraps each row once per width (in Rust, through `rb.ui.text.wrap`) and
-- keeps the result until the rows, the width or the theme change
-- (`rb.ui.theme.generation`), so a restyle reaches the cached rows too.
--
--   local view = rb.ui.kit.Scroll.new({ rows = { "first", { { text = "warn", style = "status.warn" } } } })
--   view:set_rows(more)        -- replace them
--   view:append({ "line" })    -- add at the end; with `follow` the view sticks to it
--
-- A row is a string, a list of spans, a `line` or `text` node (each wraps to
-- the width, `hang` on the row indents the rows that continue it), or any
-- other node, which keeps its own height and scrolls as a whole.

local Component = require("rb.ui.kit.class").Component
local text = require("rb.ui.kit.text")

---@class rb.ui.kit.ScrollOpts
---@field rows? table[]|fun(width: integer): table[] The rows, or a function of the width that returns them.
---@field follow? boolean Stick to the end when rows are appended while at the end.
---@field scrollbar? boolean Draw a scrollbar in the last column when the rows overflow. Default true.
---@field wrap? boolean Wrap long rows. Default true; false cuts them with `…`.
---@field empty? string What shows when there are no rows.
---@field styles? { scrollbar?: string, thumb?: string, empty?: string }

---@class rb.ui.kit.Scroll: rb.ui.kit.Component
---@field top integer The first row in view, from 0.
local Scroll = Component:extend("Scroll")

---@param opts rb.ui.kit.ScrollOpts?
function Scroll:init(opts)
  Scroll.super.init(self, opts)
  self.top = 0
  self._rows = self.opts.rows or {}
  self._cache = nil
  self._height = 1
  self._at_end = self.opts.follow == true
end

---Replace the rows.
---@param rows table[]|fun(width: integer): table[]
function Scroll:set_rows(rows)
  self._rows = rows or {}
  self._cache = nil
  self:redraw()
end

---Add rows at the end. A view that follows and is at the end stays there.
---@param rows table[]
function Scroll:append(rows)
  if type(self._rows) ~= "table" then
    error("kit.Scroll:append needs a list of rows, not a function", 2)
  end
  for _, row in ipairs(rows) do
    self._rows[#self._rows + 1] = row
  end
  local cache = self._cache
  if cache then
    for _, row in ipairs(rows) do
      self:_layout_row(row, cache.width, cache.rows)
    end
  end
  self:redraw()
end

local function is_span_list(row)
  return type(row) == "table" and row.kind == nil and row[1] ~= nil
end

-- The visual rows of `row` at `width`, appended to `out`.
function Scroll:_layout_row(row, width, out)
  local wrap = self.opts.wrap ~= false
  local hang = type(row) == "table" and row.hang or nil
  local spans
  if type(row) == "string" then
    spans = { row }
  elseif is_span_list(row) then
    spans = row
  elseif type(row) == "table" and row.kind == "line" then
    spans = row.spans
  elseif type(row) == "table" and row.kind == "text" then
    spans = { { text = row.text or "", style = row.style } }
  elseif type(row) == "table" and row.kind ~= nil then
    local height = row.height or rb.ui.renderer.height(row, width)
    height = math.max(1, math.tointeger(height) or 1)
    out[#out + 1] = { node = row, height = height, part = 0 }
    for part = 1, height - 1 do
      out[#out + 1] = { node = row, height = height, part = part }
    end
    return
  else
    spans = { tostring(row) }
  end
  if wrap then
    for _, line in ipairs(text.wrap(spans, width, { hang = hang })) do
      out[#out + 1] = { line = line }
    end
  else
    out[#out + 1] = { line = text.line(spans):truncate(width) }
  end
end

-- The visual rows at `width`, from the cache when it holds them. The cache
-- keys on the theme generation as well as the width: a theme, link or
-- active-theme change bumps it, and the rows are laid out again so what a
-- rows function styled keeps up with the theme.
function Scroll:_layout(width)
  local generation = rb.ui.theme.generation()
  local cache = self._cache
  if cache and cache.width == width and cache.generation == generation then
    return cache.rows
  end
  local rows = self._rows
  if type(rows) == "function" then
    rows = rows(width) or {}
  end
  local out = {}
  for _, row in ipairs(rows) do
    self:_layout_row(row, width, out)
  end
  self._cache = { width = width, generation = generation, rows = out }
  return out
end

---Where the view is: `top` (from 0), `height` (rows in view), `total`
---(rows at the last width) and `at_end`.
---@return { top: integer, height: integer, total: integer, at_end: boolean }
function Scroll:info()
  local total = self._cache and #self._cache.rows or 0
  return {
    top = self.top,
    height = self._height,
    total = total,
    at_end = self.top >= math.max(0, total - self._height),
  }
end

-- The largest `top` for the last layout.
function Scroll:_max_top()
  local total = self._cache and #self._cache.rows or 0
  return math.max(0, total - self._height)
end

---Scroll to row `top` (from 0), held inside the rows.
---@param top integer
function Scroll:scroll_to(top)
  local before = self.top
  self.top = math.max(0, math.min(math.floor(top), self:_max_top()))
  self._at_end = self.top >= self:_max_top()
  if self.top ~= before then
    self:emit("scroll", self.top)
  end
  return self.top ~= before
end

---Scroll by `delta` rows.
---@param delta integer
function Scroll:scroll_by(delta)
  return self:scroll_to(self.top + delta)
end

function Scroll:to_top()
  return self:scroll_to(0)
end

function Scroll:to_end()
  return self:scroll_to(math.huge)
end

local function half(self)
  return math.max(1, self._height // 2)
end

Scroll.ACTIONS = {
  next = function(self) self:scroll_by(1) end,
  prev = function(self) self:scroll_by(-1) end,
  scroll_down = function(self) self:scroll_by(1) end,
  scroll_up = function(self) self:scroll_by(-1) end,
  scroll_half_down = function(self) self:scroll_by(half(self)) end,
  scroll_half_up = function(self) self:scroll_by(-half(self)) end,
  page_down = function(self) self:scroll_by(math.max(1, self._height - 1)) end,
  page_up = function(self) self:scroll_by(-math.max(1, self._height - 1)) end,
  first = function(self) self:to_top() end,
  last = function(self) self:to_end() end,
}

-- The glyphs and the least thumb every scrollbar draws, `rb.opt.ui.scrollbar`
-- over the defaults. The option reads as a proxy (a userdata); an unset or
-- wrong-shaped field reads as anything and leaves the default.
local function scrollbar_opts()
  local out = { track = "│", thumb = "┃", min_thumb = 1 }
  local opt = rb.opt.ui.scrollbar
  if opt ~= nil then
    if type(opt.track) == "string" and opt.track ~= "" then
      out.track = opt.track
    end
    if type(opt.thumb) == "string" and opt.thumb ~= "" then
      out.thumb = opt.thumb
    end
    local least = math.tointeger(opt.min_thumb)
    if least ~= nil and least >= 1 then
      out.min_thumb = least
    end
  end
  return out
end

---A scrollbar column `height` rows high for a view of `total` rows scrolled
---to `top`: track, thumb, track. The glyphs come from
---`rb.opt.ui.scrollbar`, the one list every scrollbar — this one, the lists
---and pickers that call it, and the transcript's Rust-painted bar — shares.
---@param top integer
---@param height integer
---@param total integer
---@param track_style string?
---@param thumb_style string?
---@return table
function Scroll.bar(top, height, total, track_style, thumb_style)
  local glyphs = scrollbar_opts()
  local thumb = math.max(glyphs.min_thumb, math.floor(height * height / total + 0.5))
  thumb = math.min(thumb, height)
  local span = math.max(1, total - height)
  local pos = math.floor((height - thumb) * math.min(top, span) / span + 0.5)
  track_style = track_style or "ui.scrollbar"
  thumb_style = thumb_style or "ui.scrollbar.thumb"
  local children, constraints = {}, {}
  local function part(rows, glyph, style)
    if rows > 0 then
      children[#children + 1] = { kind = "text", text = string.rep(glyph, rows, "\n"), style = style }
      constraints[#constraints + 1] = "fixed:" .. rows
    end
  end
  part(pos, glyphs.track, track_style)
  part(thumb, glyphs.thumb, thumb_style)
  part(height - pos - thumb, glyphs.track, track_style)
  return { kind = "vstack", children = children, constraints = constraints }
end

---@param ctx { area: { width: integer, height: integer } }
---@return table
function Scroll:render(ctx)
  local area = ctx.area or {}
  local width = math.max(1, math.tointeger(area.width) or 1)
  local height = math.max(1, math.tointeger(area.height) or 1)
  local bar = self.opts.scrollbar ~= false and width > 2
  local inner = bar and width - 1 or width
  local follow = self.opts.follow and self._at_end
  local rows = self:_layout(inner)
  self._height = height
  local max_top = math.max(0, #rows - height)
  if follow then
    self.top = max_top
  else
    self.top = math.min(self.top, max_top)
  end
  self._at_end = self.top >= max_top
  if #rows == 0 then
    return {
      kind = "text",
      text = self.opts.empty or "",
      style = self:style("empty", "ui.muted"),
    }
  end
  local children, constraints = {}, {}
  local i = self.top + 1
  local last = math.min(#rows, self.top + height)
  while i <= last do
    local row = rows[i]
    if row.line then
      children[#children + 1] = row.line
      constraints[#constraints + 1] = "fixed:1"
      i = i + 1
    else
      local left = row.height - row.part
      local shown = math.min(left, last - i + 1)
      if row.part == 0 then
        children[#children + 1] = row.node
      else
        -- A block scrolled partly off the top: its rows left blank.
        children[#children + 1] = { kind = "spacer", height = shown }
      end
      constraints[#constraints + 1] = "fixed:" .. shown
      i = i + shown
    end
  end
  local content = { kind = "vstack", children = children, constraints = constraints }
  if not bar or #rows <= height then
    return content
  end
  return {
    kind = "hstack",
    children = {
      content,
      Scroll.bar(self.top, height, #rows, self:style("scrollbar", "ui.scrollbar"), self:style("thumb", "ui.scrollbar.thumb")),
    },
    constraints = { "grow:1", "fixed:1" },
  }
end

return Scroll
