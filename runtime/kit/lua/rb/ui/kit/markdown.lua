-- Markdown: a Scroll over the rows `rb.ui.markdown.rows(text, width)` draws
-- (in Rust: headings, lists, code with syntax colors, tables). The rows are
-- laid out once per width, text and theme; scrolling reuses them.
--
--   local md = rb.ui.kit.Markdown.new({ text = "# Notes\n\nSome *text*." })
--   md:set_text(other)   -- the same text keeps the layout
--   rb.ui.kit.Win.new({ style = "float", title = "notes", child = md }):mount()

local Scroll = require("rb.ui.kit.scroll")

---@class rb.ui.kit.MarkdownOpts
---@field text? string
---@field follow? boolean Stick to the end when the text grows while at the end.
---@field scrollbar? boolean Default true.
---@field empty? string
---@field styles? { scrollbar?: string, thumb?: string, empty?: string }

---@class rb.ui.kit.Markdown: rb.ui.kit.Scroll
local Markdown = Scroll:extend("Markdown")

---@param opts rb.ui.kit.MarkdownOpts?
function Markdown:init(opts)
  opts = opts or {}
  Markdown.super.init(self, {
    follow = opts.follow,
    scrollbar = opts.scrollbar,
    empty = opts.empty,
    styles = opts.styles,
    -- Rows come at the width already; cutting is a no-op guard.
    wrap = false,
  })
  self:set_text(opts.text or "")
end

---Replace the text. The same text keeps the rows it laid out.
---@param s string
function Markdown:set_text(s)
  s = tostring(s or "")
  if s == self._text then
    return
  end
  self._text = s
  if s == "" then
    self:set_rows({})
    return
  end
  self:set_rows(function(width)
    return rb.ui.markdown.rows(s, width)
  end)
end

---The text.
---@return string
function Markdown:text()
  return self._text
end

return Markdown
