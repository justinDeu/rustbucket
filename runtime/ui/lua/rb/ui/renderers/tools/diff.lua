-- The diff rows of the tool surface: the diff a file tool shows under its
-- header, from the vm's `diff` list (`runtime/doc/surfaces.md`, "tool").
-- `rb.opt.ui.tool.diff` picks the shape: `unified` draws one gutter with
-- the row's number beside its sign; `split` draws old and new side by side
-- once the width pays for it (`split_min_width`), and falls back to
-- unified below it. Columns count display cells — a wide character is two,
-- a tab the four spaces the painter spreads it over — so a split's divider
-- stays put. Self-contained: `require("rb.ui.renderers.tools.diff")`.

local visible = require("rb.ui.visible")

local M = {}

-- Sentinel that edit_file uses to mark the start of its diff payload.
-- Keep in sync with `DIFF_HEADER_MARKER` in src/tools/edit_file.rs.
local EDIT_FILE_DIFF_MARKER = "@@edit_file@@"

-- The painter spreads a tab over four spaces (`render_tree`'s
-- `sanitize_text`), so a column count expands one the same way first.
local TAB_SPACES = "    "

-- The split's divider, and the groups it and the number columns draw in.
-- The signs keep the `diff.*` groups a theme already carries.
local DIVIDER = " │ "
local LINENO_STYLE = "ui.tool.diff.lineno"
local DIVIDER_STYLE = "ui.tool.diff.gutter"

-- What the "bar" gutter draws in a sign's place.
local BAR = "▌"

-- Parse one diff row from the edit_file payload.
-- Rows are "<tag><line_no>\t<text>" where tag ∈ {'+','-',' ','@'}.
-- Returns (tag, line_no, text) or nil for malformed input.
local function parse_diff_row(row)
  if row == nil or row == "" then
    return nil
  end
  local tag = row:sub(1, 1)
  if tag ~= "+" and tag ~= "-" and tag ~= " " and tag ~= "@" then
    return nil
  end
  local tab = row:find("\t", 2, true)
  if not tab then
    return nil
  end
  local line_no = row:sub(2, tab - 1)
  local text = row:sub(tab + 1)
  return tag, line_no, text
end

local function split_lines(text)
  local lines = {}
  local normalized = tostring(text or "")
  if normalized == "" then
    return lines
  end
  -- Use a sentinel newline so the final segment (no trailing \n) is captured.
  for raw in (normalized .. "\n"):gmatch("(.-)\n") do
    lines[#lines + 1] = raw
  end
  return lines
end

-- A row's text with its tabs spread over spaces: what the painter draws and
-- what a column count must measure.
local function expand_tabs(text)
  text = tostring(text or "")
  if text:find("\t", 1, true) then
    return (text:gsub("\t", TAB_SPACES))
  end
  return text
end

-- Style for a highlighted code token on a diff or preview row. A token with
-- no group is plain code. `extra` stacks on top (context rows are dimmed, a
-- split row carries its sign's background).
local function token_style(group, extra)
  local base = group and rb.ui.markdown.syntax_style(group) or "body"
  if extra then
    return base .. "+" .. extra
  end
  return base
end

function M.token_spans(tokens, extra)
  local spans = {}
  for _, token in ipairs(tokens) do
    spans[#spans + 1] = { text = token.text, style = token_style(token.group, extra) }
  end
  return spans
end

-- ---------------------------------------------------------------------------
-- Options
-- ---------------------------------------------------------------------------

-- `rb.opt.ui.tool.diff` as one drawn shape. A value the option file would
-- refuse may still arrive from an option function, so every field falls
-- back to its default rather than erroring the draw.
-- The numbers are clamped: a function can answer anything, and an indent
-- of 1e9 would allocate a gigabyte in one call no deadline can interrupt.
local function clamp(value, low, high, default)
  value = tonumber(value)
  if value == nil or value ~= value then
    return default
  end
  return math.floor(math.min(high, math.max(low, value)))
end

local function diff_options(diff)
  diff = type(diff) == "table" and diff or {}
  return {
    layout = diff.layout == "split" and "split" or "unified",
    split_min_width = clamp(diff.split_min_width, 1, 1000, 140),
    line_numbers = diff.line_numbers ~= false,
    gutter = (diff.gutter == "bar" or diff.gutter == "none") and diff.gutter or "sign",
    indent = string.rep(" ", clamp(diff.indent, 0, 16, 2)),
    max_rows = clamp(diff.max_rows, 1, 1000, 40),
  }
end

M.options = diff_options

-- The line that says rows were left out, with the surface's expand hint:
-- its leading … is dropped, a count stands before the words.
local function more_rows_hint(opts, count)
  local text = (type(opts) == "table" and type(opts.text) == "table" and opts.text.expand)
    or "… za to expand"
  return string.format("%d more diff rows · %s", count, text:gsub("^%s*…%s*", ""))
end

-- ---------------------------------------------------------------------------
-- Highlighting
-- ---------------------------------------------------------------------------

-- Highlight the code on the rows of one hunk. Each hunk is two programs
-- interleaved: the new side is the context and `+` rows, the old side is the
-- context and `-` rows. Each side is highlighted as one stream, so a string
-- or comment that spans lines still reads right. Returns tokens per row
-- index, or nil when the file's language is unknown.
local function highlight_hunk(lang, rows)
  local tokens = {}
  local function run(first, last)
    local sides = { new = { lines = {}, rows = {} }, old = { lines = {}, rows = {} } }
    for idx = first, last do
      local tag, text = rows[idx].tag, rows[idx].text
      if tag ~= "-" then
        local side = sides.new
        side.lines[#side.lines + 1] = text
        side.rows[#side.rows + 1] = idx
      end
      if tag ~= "+" then
        local side = sides.old
        side.lines[#side.lines + 1] = text
        side.rows[#side.rows + 1] = idx
      end
    end
    for name, side in pairs(sides) do
      local lines = #side.lines > 0 and rb.ui.highlight.stream(lang, side.lines) or {}
      for n, idx in ipairs(side.rows) do
        -- Context rows take the new side's tokens.
        if name == "new" or rows[idx].tag == "-" then
          tokens[idx] = lines[n]
        end
      end
    end
  end
  local first = nil
  for idx, row in ipairs(rows) do
    if row.tag and row.tag ~= "@" then
      first = first or idx
    elseif first then
      run(first, idx - 1)
      first = nil
    end
  end
  if first then
    run(first, #rows)
  end
  return tokens
end

-- ---------------------------------------------------------------------------
-- The rows of one hunk, both layouts
-- ---------------------------------------------------------------------------

-- The hunk's rows with tab-expanded text and each row's index kept: what
-- both layouts draw from, and what the highlighter is fed.
local function prepare_rows(hunk)
  local rows = {}
  for idx, row in ipairs(hunk.rows or {}) do
    rows[idx] = {
      idx = idx,
      tag = row.tag,
      old = row.old,
      new = row.new,
      text = expand_tabs(row.text),
    }
  end
  return rows
end

-- The styles of one row tag: the sign's gutter, the plain text, the row's
-- own background (the unified layout paints it over the whole row).
local function tag_styles(tag)
  if tag == "+" then
    return "diff.ins.gutter", "diff.ins", "diff.ins.line"
  elseif tag == "-" then
    return "diff.del.gutter", "diff.del", "diff.del.line"
  elseif tag == "@" then
    return "diff.hunk", "diff.hunk", nil
  end
  return "diff.context", "diff.context", nil
end

-- The widest old and new line-number columns of `rows`.
local function number_widths(rows)
  local old_no, new_no = 0, 0
  for _, row in ipairs(rows) do
    if row.old then
      old_no = math.max(old_no, #row.old)
    end
    if row.new then
      new_no = math.max(new_no, #row.new)
    end
  end
  return old_no, new_no
end

local function number_span(number, width)
  local text = tostring(number or "")
  if width > 0 and #text < width then
    text = string.format("%" .. width .. "s", text)
  end
  return { text = text, style = LINENO_STYLE }
end

-- Spans cut to `max` display cells — a cut ends in `…` — and, with `pad`,
-- the spaces that bring the column to exactly `max`: a split's divider
-- stays put under a wide character or a tab.
local function fit_spans(spans, max, pad)
  local out, used = {}, 0
  for _, span in ipairs(spans) do
    local room = max - used
    if room <= 0 then
      break
    end
    local text = tostring(span.text or "")
    local width = rb.ui.text.width(text)
    if width <= room then
      out[#out + 1] = { text = text, style = span.style }
      used = used + width
    else
      out[#out + 1] = { text = rb.ui.text.ellipsize(text, room), style = span.style }
      used = max
      break
    end
  end
  if pad and used < max then
    out[#out + 1] = { text = string.rep(" ", max - used), style = "body" }
  end
  return out
end

-- The cell that begins a row continuing the line above it, in the cell a
-- new line's sign would take: a wrapped row cannot be mistaken for a line
-- of the diff.
local CONTINUES = "↪"

-- `blank` (a run of spaces) with its first cell the continuation mark; a
-- run of none is the mark alone.
local function continuation(blank)
  if #blank == 0 then
    return CONTINUES
  end
  return CONTINUES .. blank:sub(2)
end

-- `text` as the rows `cfg.wrap` allows, `lead` cells of the row taken: one
-- row when the diff does not wrap (the transcript's rows wrap as nodes),
-- otherwise rows of at most the room left, broken by cells with no
-- whitespace dropped, so the rows joined are the line.
local function wrapped_text(cfg, text, lead)
  local width = cfg.wrap
  if type(width) ~= "number" then
    return { text }
  end
  local room = math.max(width - lead, 8)
  text = visible(text:gsub("\r", "␍"))
  if not text:find("\t", 1, true) and rb.ui.text.width(text) <= room then
    return { text }
  end
  return rb.ui.text.wrap_plain(text, room, { mode = "char" })
end

-- A row that spans the whole width in either layout: a hunk header the
-- preview payload carries inline ("@ -1,3 +1,3") or a trailing note
-- ("(no textual change)"). An empty one draws nothing.
local function spanning_row(out, cfg, text)
  if text == nil or text == "" then
    return
  end
  local style = text:sub(1, 2) == "@ " and "diff.hunk" or "ui.tool.hint"
  for idx, piece in ipairs(wrapped_text(cfg, text, #cfg.indent)) do
    out[#out + 1] = {
      kind = "line",
      spans = {
        { text = idx == 1 and cfg.indent or continuation(cfg.indent), style = "body" },
        { text = piece, style = style },
      },
    }
  end
end

-- One hunk as unified rows: the sign (its bar, or nothing) in the gutter,
-- the row's number beside it, then the code, which wraps as any row does.
local function unified_rows(out, rows, cfg, tokens, no_width)
  for _, row in ipairs(rows) do
    if row.tag == nil then
      spanning_row(out, cfg, row.text)
    else
      local gutter_style, text_style, row_style = tag_styles(row.tag)
      local spans = { { text = cfg.indent, style = "body" } }
      local lead = #cfg.indent
      if cfg.gutter ~= "none" then
        spans[#spans + 1] = { text = cfg.gutter == "bar" and BAR or row.tag, style = gutter_style }
        spans[#spans + 1] = { text = " ", style = "body" }
        lead = lead + 2
      end
      if cfg.line_numbers then
        spans[#spans + 1] = number_span(row.new or row.old, no_width)
        spans[#spans + 1] = { text = " ", style = "body" }
        lead = lead + no_width + 1
      end
      local row_tokens = tokens and tokens[row.idx]
      if row_tokens then
        for _, span in ipairs(M.token_spans(row_tokens, row.tag == " " and "syntax.dim" or nil)) do
          spans[#spans + 1] = span
        end
        out[#out + 1] = { kind = "line", style = row_style, spans = spans }
      else
        local pieces = wrapped_text(cfg, row.text, lead)
        spans[#spans + 1] = { text = pieces[1], style = text_style }
        out[#out + 1] = { kind = "line", style = nil, spans = spans }
        -- Rows that continue the line: the indent, the mark where the sign
        -- stood, blanks where the number stood, then the next piece.
        for idx = 2, #pieces do
          local more = {}
          local mark = cfg.gutter ~= "none"
          if mark then
            more[1] = { text = cfg.indent, style = "body" }
            more[2] = { text = CONTINUES, style = gutter_style }
            more[3] = { text = string.rep(" ", lead - #cfg.indent - 1), style = "body" }
          else
            more[1] = { text = continuation(cfg.indent), style = gutter_style }
            more[2] = { text = string.rep(" ", lead - #cfg.indent), style = "body" }
          end
          more[#more + 1] = { text = pieces[idx], style = text_style }
          out[#out + 1] = { kind = "line", style = nil, spans = more }
        end
      end
    end
  end
end

-- The visual lines of a split hunk: a run of `-` rows and the `+` rows
-- after them pair index-wise (a row with no partner leaves that side
-- blank), context rows stand on both sides, headers span the row.
local function split_pairs(rows)
  local out, olds, news = {}, {}, {}
  local function flush()
    for i = 1, math.max(#olds, #news) do
      out[#out + 1] = { left = olds[i], right = news[i] }
    end
    olds, news = {}, {}
  end
  for _, row in ipairs(rows) do
    if row.tag == "-" then
      olds[#olds + 1] = row
    elseif row.tag == "+" then
      news[#news + 1] = row
    elseif row.tag == " " then
      flush()
      out[#out + 1] = { both = row }
    else
      flush()
      out[#out + 1] = { solo = row }
    end
  end
  flush()
  return out
end

-- One hunk as split rows: the old side, the divider, the new side. Each
-- side's code is cut to its column — a split row never wraps, or the sides
-- would drift apart — and the left side is padded so the divider stands at
-- one column through the whole diff. A side's sign colors its gutter, and
-- its background rides on the tokens: one row holds two sides, so no row
-- style could paint it.
local function split_rows(out, rows, cfg, tokens, shape)
  local function side(spans, row, spec, pad)
    if row == nil then
      spans[#spans + 1] = { text = string.rep(" ", spec.side), style = "body" }
      return
    end
    local gutter_style, text_style, line_style = tag_styles(row.tag)
    if cfg.gutter ~= "none" then
      spans[#spans + 1] = { text = cfg.gutter == "bar" and BAR or row.tag, style = gutter_style }
      spans[#spans + 1] = { text = " ", style = "body" }
    end
    if cfg.line_numbers then
      spans[#spans + 1] = number_span(row.old or row.new, spec.no)
      spans[#spans + 1] = { text = " ", style = "body" }
    end
    local body
    local row_tokens = tokens and tokens[row.idx]
    if row_tokens then
      local extra = row.tag == " " and "syntax.dim" or line_style
      body = M.token_spans(row_tokens, extra)
    else
      body = { { text = row.text, style = text_style } }
    end
    for _, span in ipairs(fit_spans(body, spec.text, pad)) do
      spans[#spans + 1] = span
    end
  end
  for _, pair in ipairs(split_pairs(rows)) do
    if pair.solo then
      spanning_row(out, cfg, pair.solo.text)
    else
      local row = pair.both
      local spans = { { text = cfg.indent, style = "body" } }
      side(spans, row or pair.left, shape.old, true)
      spans[#spans + 1] = { text = DIVIDER, style = DIVIDER_STYLE }
      side(spans, row or pair.right, shape.new, false)
      out[#out + 1] = { kind = "line", spans = spans }
    end
  end
end

-- The split's fixed columns: each side's width and, inside it, the cells
-- its gutter and number column take. One shape per diff, so every row
-- aligns.
local function split_shape(cfg, width, old_no, new_no)
  local side = math.floor((width - #cfg.indent - rb.ui.text.width(DIVIDER)) / 2)
  local gutter = cfg.gutter ~= "none" and 2 or 0
  local function one(no)
    local numbers = cfg.line_numbers and (no + 1) or 0
    return {
      side = side,
      no = no,
      text = math.max(1, side - gutter - numbers),
    }
  end
  return { old = one(old_no), new = one(new_no) }
end

-- The split's shape when the options and the width pay for one, nil for
-- the unified layout.
local function split_or_nil(cfg, width, old_no, new_no)
  if cfg.layout ~= "split" or type(width) ~= "number" or width < cfg.split_min_width then
    return nil
  end
  return split_shape(cfg, width, old_no, new_no)
end

-- The rows of one hunk: its header line, then its rows in the chosen
-- layout. `shape` says split, nil says unified; `tokens` holds the
-- highlighted spans per row index, or nothing for plain rows.
local function hunk_rows(hunk, rows, cfg, shape, no_width, tokens)
  local out = {}
  local header = hunk.header
  if type(header) == "string" and header ~= "" then
    spanning_row(out, cfg, header)
  end
  if shape then
    split_rows(out, rows, cfg, tokens, shape)
  else
    unified_rows(out, rows, cfg, tokens, no_width)
  end
  return out
end

-- The hunk's highlighted tokens, or nil when the file's language is
-- unknown or the caller asked for plain rows (the approval card).
local function hunk_tokens(file, rows, plain)
  if plain or #rows == 0 then
    return nil
  end
  local lang = rb.ui.highlight.language_for_path(file.path or "")
  if not lang then
    return nil
  end
  return highlight_hunk(lang, rows)
end

-- ---------------------------------------------------------------------------
-- The transcript's diff rows
-- ---------------------------------------------------------------------------

-- The rows of a vm's `diff` list: one header per file ("path +n -m"), then
-- its hunks, cut to `max_rows` with one line for what was left out. The
-- split layout needs the width the card draws at; below `split_min_width`
-- (or without one) the diff draws unified.
function M.rows(files, opts, width)
  opts = type(opts) == "table" and opts or {}
  local cfg = diff_options(opts.diff)
  files = files or {}
  -- The number columns' widths, across every file and hunk: the unified
  -- layout keeps one column, and a split's divider stays where it is from
  -- file to file, even when hunks straddle 3- and 4-digit ranges.
  local old_no, new_no = 0, 0
  for _, file in ipairs(files) do
    for _, hunk in ipairs(file.hunks or {}) do
      local o, n = number_widths(hunk.rows or {})
      old_no, new_no = math.max(old_no, o), math.max(new_no, n)
    end
  end
  local shape = split_or_nil(cfg, width, old_no, new_no)
  local no_width = math.max(old_no, new_no)
  local rows = {}
  for _, file in ipairs(files) do
    -- The counts take the colors of the rows they count.
    local header_spans
    if file.added or file.removed then
      header_spans = {
        { text = cfg.indent, style = "body" },
        { text = tostring(file.path or ""), style = "diff.header" },
        { text = "  ", style = "body" },
        { text = "+" .. tostring(file.added or 0), style = "diff.ins.gutter" },
        { text = " ", style = "body" },
        { text = "-" .. tostring(file.removed or 0), style = "diff.del.gutter" },
      }
    else
      header_spans = {
        { text = cfg.indent, style = "body" },
        { text = tostring(file.path or file.header or ""), style = "diff.header" },
      }
    end
    rows[#rows + 1] = { kind = "line", spans = header_spans }
    for _, hunk in ipairs(file.hunks or {}) do
      local hunk_row_list = prepare_rows(hunk)
      local tokens = hunk_tokens(file, hunk_row_list)
      for _, row in ipairs(hunk_rows(hunk, hunk_row_list, cfg, shape, no_width, tokens)) do
        rows[#rows + 1] = row
      end
    end
  end
  if #rows <= cfg.max_rows then
    return rows
  end
  local capped = {}
  for idx = 1, cfg.max_rows do
    capped[idx] = rows[idx]
  end
  capped[#capped + 1] = {
    kind = "line",
    spans = {
      { text = cfg.indent .. "… ", style = "ui.tool.hint" },
      { text = more_rows_hint(opts, #rows - cfg.max_rows), style = "ui.tool.hint" },
    },
  }
  return capped
end

-- The vm's `diff` list from a result's `display` payload, `{ diff = { FileDiff,
-- ... } }`: what the tool did to each file. Returns nil when the result
-- carries none, and for a file the call created: the card shows the start of
-- a new file, not all of it as one diff.
function M.from_display(display, input, as_called)
  if type(display) ~= "table" or type(display.diff) ~= "table" then
    return nil
  end
  local files
  for _, file in ipairs(display.diff) do
    if file.kind == "created" then
      return nil
    end
    local hunks, added, removed = {}, 0, 0
    for _, hunk in ipairs(file.hunks or {}) do
      local rows = {}
      local header = string.format("@ -%d,%d +%d,%d",
        hunk.old_start or 0, hunk.old_lines or 0, hunk.new_start or 0, hunk.new_lines or 0)
      local old_no, new_no = hunk.old_start or 1, hunk.new_start or 1
      for _, line in ipairs(hunk.lines or {}) do
        local tag, old_s, new_s
        if line.kind == "remove" then
          tag, old_s = "-", tostring(old_no)
          old_no = old_no + 1
          removed = removed + 1
        elseif line.kind == "add" then
          tag, new_s = "+", tostring(new_no)
          new_no = new_no + 1
          added = added + 1
        else
          tag = " "
          old_s, new_s = tostring(old_no), tostring(new_no)
          old_no = old_no + 1
          new_no = new_no + 1
        end
        rows[#rows + 1] = { tag = tag, old = old_s, new = new_s, text = line.text or "" }
      end
      hunks[#hunks + 1] = { header = header, rows = rows }
    end
    if #hunks == 0 then
      hunks[1] = { header = nil, rows = { { tag = nil, text = "(no textual change)" } } }
    end
    files = files or {}
    files[#files + 1] = {
      path = as_called(tostring(file.path or ""), input),
      added = added,
      removed = removed,
      hunks = hunks,
    }
  end
  return files
end

-- Split a payload into lines, the sentinel-newline way: every "\n"-separated
-- segment, no trailing empty one. Same shape as the tools module's
-- `split_lines`, kept local so this module stays self-contained.
local function split_lines(text)
  local lines = {}
  local normalized = tostring(text or "")
  if normalized == "" then
    return lines
  end
  for raw in (normalized .. "\n"):gmatch("(.-)\n") do
    lines[#lines + 1] = raw
  end
  return lines
end

-- The vm's `diff` list from an edit_file preview payload: a marker line, a
-- "path +n -m" header, then tagged rows. Returns nil when the payload holds
-- no marker and header; callers fall back to plain rendering.
function M.from_preview(preview, input, as_called, split_fn)
  if type(preview) ~= "string" or preview == "" then
    return nil
  end
  local lines = split_fn(preview)
  local marker_idx = nil
  for idx, line in ipairs(lines) do
    if line == EDIT_FILE_DIFF_MARKER then
      marker_idx = idx
      break
    end
  end
  if marker_idx == nil then
    return nil
  end
  local header = lines[marker_idx + 1]
  if header == nil or header == "" then
    return nil
  end
  local path, added, removed = header:match("^(.-)%s+(%+%d+)%s+(%-%d+)$")
  local rows = {}
  for idx = marker_idx + 2, #lines do
    local tag, line_no, text = parse_diff_row(lines[idx])
    rows[#rows + 1] = {
      tag = tag,
      old = tag == "-" and line_no or (tag == " " and line_no or nil),
      new = tag == "+" and line_no or (tag == " " and line_no or nil),
      text = text or lines[idx],
    }
  end
  return {
    {
      -- `M.rows` composes the header from the path and the counts, so the
      -- path stays the bare name the call used; the captures keep their
      -- signs, which the counts shed.
      path = path and as_called(path, input) or header,
      added = math.abs(tonumber(added) or 0),
      removed = math.abs(tonumber(removed) or 0),
      hunks = { { header = nil, rows = rows } },
    },
  }
end

-- ---------------------------------------------------------------------------
-- The approval card's preview
-- ---------------------------------------------------------------------------

-- The rows the native approval card's diff preview draws
-- (`crates/rb-tui/src/runtime/approval_card.rs`): the first hunk of an
-- edit's or a write's marker payload, laid out with the same
-- `rb.opt.ui.tool.diff` options the transcript's cards draw with, read
-- through the option machinery. No file header — the card's title names
-- the path and the counts — no syntax tokens (the card draws plain rows),
-- and the row budget is the card's own `cap`, not the transcript's
-- `max_rows`. Returns `{ rows = { { { text, style }, ... }, ... },
-- hidden = n }` — plain span rows, because the card paints text and style
-- names, not nodes — or nil when the payload holds no marker diff, so the
-- caller keeps its own drawing.
-- The payload's first `keep` lines, and how many lines it holds in all.
-- Counting walks the newlines (cheap) and cutting slices once: nothing of
-- the lines past `keep` is parsed or laid out.
local function head_lines(text, keep)
  local total, pos, cut = 0, 1, #text
  while true do
    local at = string.find(text, "\n", pos, true)
    if not at then
      if pos <= #text then
        total = total + 1
      end
      break
    end
    total = total + 1
    if total == keep then
      cut = at - 1
    end
    pos = at + 1
  end
  return total > keep and text:sub(1, cut) or text, total
end

function M.approval_preview_rows(text, width, cap)
  if type(text) ~= "string" or text == "" then
    return nil
  end
  local limit0 = math.max(1, tonumber(cap) or 40)
  -- Past the cap nothing is shown, so nothing is parsed: the marker, the
  -- header and a few rows more than the card can hold are enough.
  local total
  text, total = head_lines(text, limit0 + 2 + 4)
  M.last_parsed_lines = math.min(total, limit0 + 2 + 4)
  local files = M.from_preview(text, nil, function(path)
    return path
  end, split_lines)
  local file = files and files[1] or nil
  local hunk = file and file.hunks and file.hunks[1] or nil
  if not hunk then
    return nil
  end
  local cfg = diff_options(rb.ui.surface.opt("tool", "diff", {}))
  -- Always unified: the split layout cuts each side to half the width with
  -- an ellipsis, and a card where the user approves a change must show the
  -- whole line it approves.
  cfg.layout = "unified"
  -- And every row wraps to the card: a line wider than the card continues
  -- on the rows below it, so nothing the user approves is clipped.
  cfg.wrap = width
  local limit = math.max(1, tonumber(cap) or cfg.max_rows)
  local rows = prepare_rows(hunk)
  local old_no, new_no = number_widths(rows)
  local drawn = hunk_rows(hunk, rows, cfg,
    split_or_nil(cfg, width, old_no, new_no), math.max(old_no, new_no), nil)
  local shown = math.min(#drawn, limit)
  local out = {}
  for idx = 1, shown do
    out[idx] = drawn[idx].spans
  end
  -- What the cut left out: every line past the marker and header, less the
  -- rows shown.
  return { rows = out, hidden = math.max(#drawn - shown, total - 2 - shown) }
end

return M
