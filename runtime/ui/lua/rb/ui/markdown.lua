-- Markdown presentation for transcript text.
--
-- Rust parses (`rb.ui.markdown.parse`: blocks and flat inline runs, with the
-- boundary between finished and still-changing blocks), measures and wraps
-- (`rb.ui.text`) and tokenizes code (`rb.ui.highlight`). Everything the reader
-- sees is decided here: which style each construct gets, the glyphs, the
-- indents, how a table fits its panel. Override `rb.ui.markdown.styles` and
-- `rb.ui.markdown.glyphs` to restyle, or replace `rb.ui.markdown.layout_block`
-- to change a construct wholesale, then call `rb.ui.markdown.clear_cache()`.
--
-- Rows are `line` and `spacer` nodes with no prefix. A caller adds its own
-- bullet and gutter with `prefix_rows`. Row tables are cached and shared:
-- treat them as read-only.

local md = rb.ui.markdown
local text_api = rb.ui.text
local highlight = rb.ui.highlight

md.glyphs = {
  bullets = { "•", "◦", "▪" },
  task_done = "☑",
  task_todo = "☐",
  quote = "▎",
  rule = "─",
  alerts = { note = "ℹ", tip = "✦", important = "‼", warning = "▲", caution = "✖" },
  table = {
    h = "─", v = "│",
    top_left = "╭", top = "┬", top_right = "╮",
    mid_left = "├", mid = "┼", mid_right = "┤",
    bottom_left = "╰", bottom = "┴", bottom_right = "╯",
  },
}

md.styles = {
  body = "body",
  heading = {
    "markdown.heading.1", "markdown.heading.2", "markdown.heading.3",
    "markdown.heading", "markdown.heading", "markdown.heading",
  },
  strong = "markdown.strong",
  emphasis = "markdown.emphasis",
  strike = "markdown.strike",
  code_inline = "markdown.code.inline",
  code_block = "markdown.code.block",
  code = "markdown.code",
  code_lang = "markdown.code.lang",
  link = "markdown.link",
  link_target = "markdown.link.target",
  image = "markdown.image",
  quote = "markdown.quote",
  quote_bar = "markdown.quote.bar",
  bullet = "markdown.list.bullet",
  number = "markdown.list.number",
  task_done = "markdown.task.done",
  task_todo = "markdown.task.todo",
  rule = "markdown.rule",
  table_border = "markdown.table.border",
  table_header = "markdown.table.header",
  html = "markdown.html",
  alert = {
    note = "markdown.alert.note",
    tip = "markdown.alert.tip",
    important = "markdown.alert.important",
    warning = "markdown.alert.warning",
    caution = "markdown.alert.caution",
  },
}

-- Highlight group (from `rb.ui.highlight`) to style name. A group missing from
-- this table is styled `syntax.<group>`.
md.syntax_styles = {
  ["diff.ins"] = "diff.ins",
  ["diff.del"] = "diff.del",
  ["diff.hunk"] = "diff.hunk",
  ["diff.header"] = "diff.header",
  ["markup.heading"] = "markdown.heading",
  ["markup.bold"] = "markdown.strong",
  ["markup.italic"] = "markdown.emphasis",
  ["markup.link"] = "markdown.link",
  ["invalid"] = "status.err",
}

-- Texts longer than this are not laid out as Markdown. One panel render has a
-- wall-clock budget, and a reply this long is a file dump, not prose.
md.max_bytes = 768 * 1024

function md.syntax_style(group)
  return md.syntax_styles[group] or ("syntax." .. group)
end

-- The shell grammar scopes everything after a command name as one "argument"
-- run. Split that run by word so a number and a path read differently from a
-- plain word. Other groups pass through.
function md.shell_tokens(tokens)
  local out = {}
  for _, token in ipairs(tokens) do
    if token.group ~= "argument" then
      out[#out + 1] = token
    else
      for space, word in token.text:gmatch("(%s*)(%S*)") do
        if space ~= "" then out[#out + 1] = { text = space, group = "argument" } end
        if word ~= "" then
          local group = "argument"
          if word:match("^%-?%d+%.?%d*$") then
            group = "number"
          elseif word:find("/", 1, true) or word:match("^[~.]") or word:match("%.%a+$") then
            group = "path"
          end
          out[#out + 1] = { text = word, group = group }
        end
      end
    end
  end
  -- One token per run of a group, as the highlighter returns them.
  local merged = {}
  for _, token in ipairs(out) do
    local last = merged[#merged]
    if last and last.group == token.group then
      last.text = last.text .. token.text
    else
      merged[#merged + 1] = { text = token.text, group = token.group }
    end
  end
  return merged
end

-- ── helpers ────────────────────────────────────────────────────────────────

local function line(spans, style)
  return { kind = "line", spans = spans, style = style }
end

local function blank()
  return { kind = "spacer", height = 1 }
end

-- Stack style names: later names win on color, modifiers add up. The painter
-- resolves `a+b`.
local function join(a, b, c, d)
  if b == nil and c == nil and d == nil then
    return a
  end
  local parts = {}
  if a then parts[#parts + 1] = a end
  if b then parts[#parts + 1] = b end
  if c then parts[#parts + 1] = c end
  if d then parts[#parts + 1] = d end
  return table.concat(parts, "+")
end

local function append(out, rows)
  local n = #out
  for i = 1, #rows do
    out[n + i] = rows[i]
  end
end

local function spaces(n)
  return string.rep(" ", n)
end

-- Prepend spans to every line row: `first` on the first line row, `rest` on
-- the others. Spacers pass through. Builds new row tables; the span tables
-- inside are shared.
function md.prefix_rows(rows, first, rest, out)
  out = out or {}
  local seen_line = false
  for i = 1, #rows do
    local row = rows[i]
    if row.kind == "line" then
      local prefix = seen_line and rest or first
      seen_line = true
      local spans = {}
      local n = #prefix
      for j = 1, n do
        spans[j] = prefix[j]
      end
      local src = row.spans
      for j = 1, #src do
        spans[n + j] = src[j]
      end
      out[#out + 1] = { kind = "line", style = row.style, spans = spans }
    else
      out[#out + 1] = row
    end
  end
  return out
end

local function has_line_row(rows)
  for i = 1, #rows do
    if rows[i].kind == "line" then
      return true
    end
  end
  return false
end

-- Two-generation cache: lookups hit the current generation, then the previous
-- one (and promote). When the current generation is full it becomes the
-- previous one and the old previous is dropped. Bounded, O(1), no timestamps.
local function new_cache(limit)
  return { cur = {}, old = {}, n = 0, limit = limit }
end

local function cache_get(cache, key)
  local value = cache.cur[key]
  if value ~= nil then
    return value
  end
  value = cache.old[key]
  if value ~= nil then
    cache.cur[key] = value
    cache.n = cache.n + 1
  end
  return value
end

local function cache_put(cache, key, value)
  cache.cur[key] = value
  cache.n = cache.n + 1
  if cache.n > cache.limit then
    cache.old = cache.cur
    cache.cur = {}
    cache.n = 0
  end
end

local block_cache = new_cache(1500)
local doc_cache = new_cache(300)

function md.clear_cache()
  block_cache = new_cache(1500)
  doc_cache = new_cache(300)
end

-- ── inline runs ────────────────────────────────────────────────────────────

local function inline_spans(runs, base)
  local S = md.styles
  local spans = {}
  for _, run in ipairs(runs) do
    local style = base
    if run.code then
      style = join(style, S.code_inline)
    else
      if run.bold then style = join(style, S.strong) end
      if run.italic then style = join(style, S.emphasis) end
      if run.strike then style = join(style, S.strike) end
    end
    if run.image then style = join(style, S.image) end
    if run.href then style = join(style, S.link) end
    spans[#spans + 1] = { text = run.text, style = style }
    if run.href_after then
      spans[#spans + 1] = { text = " (" .. run.href_after .. ")", style = join(base, S.link_target) }
    end
  end
  return spans
end

local function wrapped_lines(spans, width, out)
  for _, row in ipairs((text_api.wrap(spans, width))) do
    out[#out + 1] = line(row)
  end
  return out
end

-- ── blocks ─────────────────────────────────────────────────────────────────

local layout_blocks

local function layout_paragraph(block, width, st, out)
  wrapped_lines(inline_spans(block.inlines, st.base), width, out)
end

local function layout_heading(block, width, st, out)
  local level = math.max(1, math.min(6, tonumber(block.level) or 1))
  wrapped_lines(inline_spans(block.inlines, md.styles.heading[level]), width, out)
end

-- A code block. `st.open_code` is set while the block is the growing tail of a
-- stream. It keeps the rows of the lines that are complete, so an update lays
-- out and highlights the new lines and the last one, not the whole block. The
-- kept rows are checked against the text on every call (a hash of the bytes
-- they came from), so a text that does not extend them starts over.
local function layout_code(block, width, st, out)
  local S = md.styles
  local inner = math.max(1, width - 2)
  local lang = block.lang
  local text = block.text or ""
  if lang == "mermaid" or lang == "excalidraw" then
    local preview
    if st.open_code then
      preview = { message = "Receiving diagram…" }
    else
      preview = md.diagram(lang, text, inner)
    end
    if preview then
      local function action(key)
        return "diagram-action/" .. key .. "/" .. preview.handle
      end
      if preview.text then
        for row in preview.text:gmatch("[^\n]+") do
          out[#out + 1] = line({ { text = "  " .. row, style = S.body, id = action("v") } })
        end
      elseif preview.rows then
        for i = 0, preview.rows - 1 do
          out[#out + 1] = line({ { text = " ", id = "diagram/" .. preview.id .. "/" .. i .. "/" .. preview.rows } })
        end
      else
        out[#out + 1] = line({ { text = "  " .. preview.message, style = S.body } })
      end
      if preview.handle and width >= 20 then
        local copy = width >= 26 and "[ Copy image ]" or "[ Copy ]"
        out[#out + 1] = line({ { text = " " } })
        out[#out + 1] = line({
          { text = spaces(width - #copy - 12) },
          { text = copy, style = S.link, id = action("c") },
          { text = "  " },
          { text = "[ Export ]", style = S.link, id = action("e") },
        })
      end
      return
    end
  end
  local base = join(S.code_block, S.code)

  -- One panel row: a space of padding, the content, then padding to the
  -- full width so the background reads as a block.
  local function fill(spans, content_width)
    local row = { { text = " ", style = S.code_block } }
    for i = 1, #spans do
      row[i + 1] = spans[i]
    end
    row[#row + 1] = { text = spaces(math.max(0, width - 1 - content_width)), style = S.code_block }
    return line(row)
  end

  if lang then
    -- A long or wide info string is cut to the panel, like a code line.
    local label = { { text = lang, style = join(S.code_block, S.code_lang) } }
    local rows, widths = text_api.wrap(label, inner, { mode = "char" })
    out[#out + 1] = fill(rows[1] or {}, widths[1] or 0)
  end

  local memo = st.open_code
  local kept_lines, kept_bytes = 0, 0
  if memo then
    if memo.lang == lang
      and memo.width == width
      and memo.bytes <= #text
      and (memo.bytes == 0 or text_api.hash(text, memo.bytes) == memo.hash)
    then
      kept_lines, kept_bytes = memo.lines, memo.bytes
    else
      memo.rows, memo.group_styles, memo.lines, memo.bytes = {}, {}, 0, 0
    end
    memo.lang, memo.width = lang, width
    for i = 1, #memo.rows do
      out[#out + 1] = memo.rows[i]
    end
  end

  local tokens = lang and highlight.lines(lang, text, kept_lines + 1) or nil
  local group_styles = memo and memo.group_styles or {}
  local shell = tokens and (highlight.language(lang) or ""):lower():find("bash", 1, true) ~= nil

  local pos, index = kept_bytes + 1, kept_lines
  while true do
    local nl = text:find("\n", pos, true)
    local raw = text:sub(pos, (nl or (#text + 1)) - 1)
    index = index + 1
    local spans
    local line_tokens = tokens and tokens[index - kept_lines]
    if line_tokens and shell then
      line_tokens = md.shell_tokens(line_tokens)
    end
    if line_tokens then
      spans = {}
      for _, token in ipairs(line_tokens) do
        local style = base
        if token.group then
          style = group_styles[token.group]
          if style == nil then
            style = join(base, md.syntax_style(token.group))
            group_styles[token.group] = style
          end
        end
        spans[#spans + 1] = { text = token.text, style = style }
      end
    else
      spans = { { text = raw, style = base } }
    end
    local rows, widths = text_api.wrap(spans, inner, { mode = "char" })
    for r, row in ipairs(rows) do
      local built = fill(row, widths[r])
      out[#out + 1] = built
      if nl and memo then
        memo.rows[#memo.rows + 1] = built
      end
    end
    if not nl then
      break
    end
    if memo then
      memo.lines, memo.bytes = index, nl
    end
    pos = nl + 1
  end
  if memo and memo.bytes > 0 then
    memo.hash = text_api.hash(text, memo.bytes)
  end
end

local function layout_rule(block, width, st, out)
  local n = math.max(1, math.min(width, 60))
  out[#out + 1] = line({ { text = string.rep(md.glyphs.rule, n), style = md.styles.rule } })
end

local function layout_html(block, width, st, out)
  wrapped_lines({ { text = block.text or "", style = md.styles.html } }, width, out)
end

local function layout_list(block, width, st, out)
  local S, G = md.styles, md.glyphs
  local items = block.items or {}
  if width < 8 then
    -- Nested so deep that the indent would leave no room: just the text.
    for _, item in ipairs(items) do
      layout_blocks(item.blocks or {}, width, st, out, true)
    end
    return
  end
  local depth = st.depth
  local bullet = G.bullets[(depth % #G.bullets) + 1]
  local number_width = 0
  if block.ordered then
    number_width = #tostring((block.start or 1) + #items - 1)
  end
  local marker_width = block.ordered and (number_width + 2) or 2
  local inner_width = math.max(1, width - marker_width)
  local inner_state = { base = st.base, depth = depth + 1 }

  for index, item in ipairs(items) do
    if index > 1 and not block.tight then
      out[#out + 1] = blank()
    end
    local marker
    if item.task ~= nil then
      local done = item.task == true
      marker = {
        text = (done and G.task_done or G.task_todo) .. spaces(marker_width - 1),
        style = done and S.task_done or S.task_todo,
      }
    elseif block.ordered then
      marker = {
        text = string.format("%" .. number_width .. "d. ", (block.start or 1) + index - 1),
        style = S.number,
      }
    else
      marker = { text = bullet .. spaces(marker_width - 1), style = S.bullet }
    end
    local indent = { text = spaces(marker_width) }
    local inner = {}
    layout_blocks(item.blocks or {}, inner_width, inner_state, inner, block.tight)
    if #inner == 0 then
      out[#out + 1] = line({ marker })
    else
      md.prefix_rows(inner, { marker }, { indent }, out)
    end
  end
end

local ALERT_TITLES = {
  note = "Note", tip = "Tip", important = "Important", warning = "Warning", caution = "Caution",
}

local function layout_quote(block, width, st, out)
  local S, G = md.styles, md.glyphs
  if width < 8 then
    layout_blocks(block.blocks or {}, width, st, out, false)
    return
  end
  local inner_width = math.max(1, width - 2)
  local inner_state = { base = S.quote, depth = st.depth }
  local inner = {}
  if block.alert then
    local style = S.alert[block.alert] or S.quote
    inner[#inner + 1] = line({
      { text = (G.alerts[block.alert] or "ℹ") .. " " .. (ALERT_TITLES[block.alert] or block.alert), style = join(style) },
    })
  end
  layout_blocks(block.blocks or {}, inner_width, inner_state, inner, false)
  local bar_style = block.alert and S.alert[block.alert] or S.quote_bar
  local bar = { { text = G.quote .. " ", style = bar_style } }
  for _, row in ipairs(inner) do
    if row.kind == "line" then
      md.prefix_rows({ row }, bar, bar, out)
    else
      out[#out + 1] = line({ bar[1] })
    end
  end
end

-- Tables ---------------------------------------------------------------------

local function longest_word(spans)
  local best = 0
  for _, span in ipairs(spans) do
    for word in span.text:gmatch("%S+") do
      local w = text_api.width(word)
      if w > best then best = w end
    end
  end
  return best
end

local function table_cell(runs, base)
  local spans = inline_spans(runs, base)
  local rows, widths = text_api.wrap(spans, 10000)
  local natural = 0
  for _, w in ipairs(widths) do
    if w > natural then natural = w end
  end
  return { spans = spans, rows = rows, widths = widths, natural = natural, longest = longest_word(spans) }
end

-- Column widths that fit `avail` cells, or nil when even the narrowest
-- readable columns do not fit.
local function column_widths(natural, minimum, avail)
  local n = #natural
  local total_natural, total_min = 0, 0
  for c = 1, n do
    total_natural = total_natural + natural[c]
    total_min = total_min + minimum[c]
  end
  if total_natural <= avail then
    return natural
  end
  if total_min > avail then
    return nil
  end
  local widths = {}
  local want_total, used = 0, 0
  for c = 1, n do
    widths[c] = minimum[c]
    want_total = want_total + (natural[c] - minimum[c])
    used = used + minimum[c]
  end
  local spare = avail - used
  for c = 1, n do
    local want = natural[c] - minimum[c]
    local extra = math.floor(spare * want / want_total)
    widths[c] = widths[c] + extra
    used = used + extra
  end
  -- Hand out what rounding left, to the columns that are cut the most.
  local leftover = avail - used
  while leftover > 0 do
    local pick, deficit = nil, 0
    for c = 1, n do
      local d = natural[c] - widths[c]
      if d > deficit then
        pick, deficit = c, d
      end
    end
    if not pick then break end
    widths[pick] = widths[pick] + 1
    leftover = leftover - 1
  end
  return widths
end

local function border_row(widths, left, mid, right)
  local T = md.glyphs.table
  local parts = {}
  for c, w in ipairs(widths) do
    parts[#parts + 1] = string.rep(T.h, w + 2)
  end
  return line({ { text = left .. table.concat(parts, mid) .. right, style = md.styles.table_border } })
end

local function table_stacked(block, header, body, width, out)
  local S = md.styles
  for r, cells in ipairs(body) do
    if r > 1 then
      out[#out + 1] = line({ { text = string.rep(md.glyphs.rule, math.min(width, 24)), style = S.rule } })
    end
    for c, cell in ipairs(cells) do
      local spans = { { text = (header[c] and header[c].plain or "") .. ": ", style = S.table_header } }
      for _, span in ipairs(cell.spans) do
        spans[#spans + 1] = span
      end
      wrapped_lines(spans, width, out)
    end
  end
end

local function layout_table(block, width, st, out)
  local S, T = md.styles, md.glyphs.table
  local ncols = #(block.header or {})
  for _, row in ipairs(block.rows or {}) do
    if #row > ncols then ncols = #row end
  end
  if ncols == 0 then
    return
  end

  local header = {}
  for c = 1, ncols do
    header[c] = table_cell((block.header or {})[c] or {}, S.table_header)
    local plain = {}
    for _, span in ipairs(header[c].spans) do plain[#plain + 1] = span.text end
    header[c].plain = table.concat(plain)
  end
  local body = {}
  for r, row in ipairs(block.rows or {}) do
    body[r] = {}
    for c = 1, ncols do
      body[r][c] = table_cell(row[c] or {}, S.body)
    end
  end

  local natural, minimum = {}, {}
  for c = 1, ncols do
    natural[c] = header[c].natural
    local longest = header[c].longest
    for r = 1, #body do
      local cell = body[r][c]
      if cell.natural > natural[c] then natural[c] = cell.natural end
      if cell.longest > longest then longest = cell.longest end
    end
    natural[c] = math.max(1, natural[c])
    minimum[c] = math.min(natural[c], math.max(3, math.min(longest, 12)))
  end

  local overhead = 3 * ncols + 1
  local widths = column_widths(natural, minimum, width - overhead)
  if widths == nil then
    table_stacked(block, header, body, width, out)
    return
  end

  local border = S.table_border
  local align = block.align or {}

  -- A row's cells wrapped to their column. Cells that already fit keep their
  -- natural wrap.
  local function fitted(cell, w)
    if cell.natural <= w then
      return cell.rows, cell.widths
    end
    return text_api.wrap(cell.spans, w)
  end

  local multiline = false
  local function layout_row(cells)
    local columns, height = {}, 1
    for c = 1, ncols do
      local rows, row_widths = fitted(cells[c], widths[c])
      columns[c] = { rows = rows, widths = row_widths }
      if #rows > height then height = #rows end
    end
    if height > 1 then multiline = true end
    local lines = {}
    for k = 1, height do
      local spans = { { text = T.v .. " ", style = border } }
      for c = 1, ncols do
        local col = columns[c]
        local cell_row = col.rows[k] or {}
        local used = col.widths[k] or 0
        local pad = widths[c] - used
        local mode = align[c]
        local left_pad, right_pad = 0, pad
        if mode == "right" then
          left_pad, right_pad = pad, 0
        elseif mode == "center" then
          left_pad = math.floor(pad / 2)
          right_pad = pad - left_pad
        end
        if left_pad > 0 then spans[#spans + 1] = { text = spaces(left_pad) } end
        for _, span in ipairs(cell_row) do spans[#spans + 1] = span end
        if right_pad > 0 then spans[#spans + 1] = { text = spaces(right_pad) } end
        spans[#spans + 1] = { text = (c < ncols) and (" " .. T.v .. " ") or (" " .. T.v), style = border }
      end
      lines[#lines + 1] = line(spans)
    end
    return lines
  end

  local header_lines = layout_row(header)
  local body_lines = {}
  for r = 1, #body do
    body_lines[r] = layout_row(body[r])
  end

  out[#out + 1] = border_row(widths, T.top_left, T.top, T.top_right)
  append(out, header_lines)
  out[#out + 1] = border_row(widths, T.mid_left, T.mid, T.mid_right)
  for r = 1, #body_lines do
    if multiline and r > 1 then
      out[#out + 1] = border_row(widths, T.mid_left, T.mid, T.mid_right)
    end
    append(out, body_lines[r])
  end
  out[#out + 1] = border_row(widths, T.bottom_left, T.bottom, T.bottom_right)
end

local LAYOUTS = {
  paragraph = layout_paragraph,
  heading = layout_heading,
  code = layout_code,
  rule = layout_rule,
  html = layout_html,
  list = layout_list,
  quote = layout_quote,
  table = layout_table,
}

-- Lay out one block into `out`. `st` carries the base style and list depth.
function md.layout_block(block, width, st, out)
  local layout = LAYOUTS[block.type]
  if layout then
    layout(block, math.max(1, width), st, out)
  end
  return out
end

-- Blocks one after another. `tight` drops the blank row between them (the
-- paragraph and nested list inside a tight list item).
layout_blocks = function(blocks, width, st, out, tight)
  for i, block in ipairs(blocks) do
    if i > 1 and not tight then
      out[#out + 1] = blank()
    end
    md.layout_block(block, width, st, out)
  end
  return out
end

local function root_state()
  return { base = md.styles.body, depth = 0 }
end

-- A top-level block's rows, from the cache when the same source was laid out
-- at this width in this theme before.
local function cached_block_rows(block, width, theme)
  local key = theme .. ":" .. tostring(block.hash) .. ":" .. width
  local rows = cache_get(block_cache, key)
  if rows == nil then
    rows = md.layout_block(block, width, root_state(), {})
    cache_put(block_cache, key, rows)
  end
  return rows
end

local function active_theme()
  return rb.ui.theme.active() or ""
end

-- ── public layout entry points ─────────────────────────────────────────────

-- The rows of a finished Markdown text. The returned array is cached: do not
-- modify it or its rows.
function md.rows(text, width)
  width = math.max(1, width)
  local theme = active_theme()
  local key = theme .. ":" .. tostring(text_api.hash(text)) .. ":" .. width
  local rows = cache_get(doc_cache, key)
  if rows ~= nil then
    return rows
  end
  rows = {}
  local parsed = md.parse(text, 0)
  for i, block in ipairs(parsed.blocks) do
    if i > 1 then
      rows[#rows + 1] = blank()
    end
    append(rows, cached_block_rows(block, width, theme))
  end
  cache_put(doc_cache, key, rows)
  return rows
end

-- Streaming state for one growing text. Hold one per stream and pass it to
-- every `stream_rows` call. Drop it when the stream ends.
function md.new_stream()
  return {
    offset = 0,
    blocks = 0,
    -- Whether `rows` holds a line row yet. `first` goes on the first line row,
    -- and a block can lay out as nothing (an empty quote).
    has_line = false,
    rows = {},
    len = -1,
    tail_rows = {},
    open_code = { rows = {}, group_styles = {}, lines = 0, bytes = 0 },
  }
end

-- Rows for the text so far, each with `first` or `rest` spans prepended. The
-- rows of blocks that can no longer change are built once and kept. Only the
-- unstable tail is laid out again, and only when the text changed.
--
-- The kept rows belong to the first `st.offset` bytes of the text. A hash of
-- those bytes is checked on every call, so a text that is not the continuation
-- of the last one (a new turn that opens with the same words) starts over.
function md.stream_rows(st, text, width, first, rest)
  width = math.max(1, width)
  local theme = active_theme()
  local len = #text
  local whole = text_api.hash(text)
  if st.out ~= nil and st.width == width and st.theme == theme and st.len == len and st.hash == whole then
    return st.out
  end
  if st.width ~= width
    or st.theme ~= theme
    or len < st.offset
    or (st.offset > 0 and text_api.hash(text, st.offset) ~= st.prefix_hash)
  then
    st.offset, st.blocks, st.has_line, st.rows, st.out = 0, 0, false, {}, nil
    st.open_code, st.tail_rows = { rows = {}, group_styles = {}, lines = 0, bytes = 0 }, {}
  end
  st.width, st.theme = width, theme

  local parsed = md.parse(text, st.offset)
  local blocks = parsed.blocks
  for i = 1, parsed.stable do
    local rows = {}
    if st.blocks > 0 then
      rows[1] = blank()
    end
    append(rows, cached_block_rows(blocks[i], width, theme))
    md.prefix_rows(rows, st.has_line and rest or first, rest, st.rows)
    st.has_line = st.has_line or has_line_row(rows)
    st.blocks = st.blocks + 1
  end
  st.offset = parsed.next
  st.prefix_hash = text_api.hash(text, st.offset)

  -- The tail blocks. One that is the same source as in the last call keeps
  -- its rows (a finished code block waiting behind a short paragraph would
  -- otherwise be laid out again on every chunk). The last block is the one
  -- that grows. A code block there keeps the rows of its complete lines.
  local out = {}
  append(out, st.rows)
  local tail = {}
  local count = st.blocks
  local last_rows = {}
  for i = parsed.stable + 1, #blocks do
    local block = blocks[i]
    if count > 0 then
      tail[#tail + 1] = blank()
    end
    local rows = st.tail_rows[block.hash]
    if rows == nil then
      local state = root_state()
      if i == #blocks and block.type == "code" then
        state.open_code = st.open_code
      end
      rows = md.layout_block(block, width, state, {})
    end
    last_rows[block.hash] = rows
    append(tail, rows)
    count = count + 1
  end
  st.tail_rows = last_rows
  md.prefix_rows(tail, st.has_line and rest or first, rest, out)
  st.out = out
  st.len = len
  st.hash = whole
  return out
end
