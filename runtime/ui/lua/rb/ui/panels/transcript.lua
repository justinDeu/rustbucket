-- Transcript panel — renders the conversation message list.

-- The frame's resolved `roles` and `spacing` options, when no function holds
-- them (a function option is resolved per message, with its vm). Set by each
-- prepare, read by every message the frame lays out — declared here, before
-- the first read, so the reads see the locals, not globals.
local frame_roles, frame_spacing

local job_clock = require("rb.ui.job_clock")

local group_background_agents = false
local group_agent_calls = false

-- One `spawn` tool runs children in the foreground and the background, so
-- the grouping looks at the call, not the name: a background call answers
-- `{spawn_id, alias, status: "running"}` at once, a foreground one only its
-- final payload, and a call still pending says which it is in its input.
local function grouped_tool(name)
  return (group_background_agents or group_agent_calls) and name == "spawn"
end

local function spacer(height)
  return { kind = "spacer", height = height }
end

local function line_node(text, style)
  return {
    kind = "line",
    spans = {
      { text = text, style = style },
    },
  }
end


local function is_blank(text)
  return tostring(text or ""):match("^%s*$") ~= nil
end

-- ── Fold state ──────────────────────────────────────────────────────────────
--
-- Single source of truth for effective fold state, shared by the renderer
-- (collapsed vs open) and the published item_map (what Rust toggles). Must
-- match the contract: edit_file diffs stay visible by default; read_file,
-- shell, and thinking collapse by default. An explicit user override in
-- ctx.folds wins over the per-type default.

local FOLD_TOOL_TYPES = {
  read_file = true,
  shell = true,
  edit_file = true,
  write_file = true,
  grep = true,
  glob = true,
  spawn = true,
  wait = true,
  spawn_cancel = true,
}

-- Thinking opens by default only while the frame says so:
-- `roles.thinking.collapsed = false`, flipped by <C-o> (`ctx.thinking_flipped`).
-- Set once per frame in the render, before any fold state is read.
local thinking_default_open = false

local function default_open(fold_type)
  if fold_type == "thinking" then
    return thinking_default_open
  end
  return fold_type == "edit_file" or fold_type == "write_file"
end

local function effective_open(folds, fold_id, fold_type)
  local override = folds and folds[fold_id]
  if override ~= nil then
    return override == true
  end
  return default_open(fold_type)
end

-- The one-column navigation gutter: the cursor item's rows carry the cursor
-- glyph, every other row a blank of equal width, so the content column never
-- shifts as the cursor moves. The glyphs are `rb.opt.ui.transcript.gutter`
-- (resolved once per frame by `set_gutter`, before any row is built or
-- reused); a glyph that is not one column wide falls back to the default, so
-- a wide option can never shift the content column.
local CURSOR_GUTTER = "▌"
local BLANK_GUTTER = " "

local function one_cell(text, fallback)
  if type(text) == "string" and rb.ui.text.width(text) == 1 then
    return text
  end
  return fallback
end

local function set_gutter(gutter)
  CURSOR_GUTTER = one_cell(gutter and gutter.cursor, "▌")
  BLANK_GUTTER = one_cell(gutter and gutter.blank, " ")
end

-- Prepend the one-cell navigation gutter to EVERY row in an item's range
-- [first_idx, last_idx]. The cursor item gets its glyph down its whole
-- height plus a highlighted line background, so the focused item is obvious
-- at a glance; other items get a blank gutter of equal width so the content
-- column never shifts as the cursor moves. Only `line` rows can carry a
-- gutter span; spacer rows are skipped.
local function apply_gutter(rows, first_idx, last_idx, is_cursor)
  for idx = first_idx, last_idx do
    local row = rows[idx]
    if type(row) == "table" and row.kind == "line" and type(row.spans) == "table" then
      table.insert(row.spans, 1, {
        text = is_cursor and CURSOR_GUTTER or BLANK_GUTTER,
        style = is_cursor and "ui.transcript.gutter.cursor" or "body",
      })
      if is_cursor then
        row.style = "ui.transcript.cursor.line"
      end
    end
  end
end

local function encode_value(value)
  local value_type = type(value)
  if value_type == "table" then
    local is_array = true
    local max_index = 0
    for key, _ in pairs(value) do
      if type(key) ~= "number" then
        is_array = false
        break
      end
      if key > max_index then
        max_index = key
      end
    end
    local parts = {}
    if is_array then
      for index = 1, max_index do
        parts[#parts + 1] = encode_value(value[index])
      end
      return "[" .. table.concat(parts, ", ") .. "]"
    end
    local keys = {}
    for key, _ in pairs(value) do
      keys[#keys + 1] = tostring(key)
    end
    table.sort(keys)
    for _, key in ipairs(keys) do
      parts[#parts + 1] = string.format("%s: %s", key, encode_value(value[key]))
    end
    return "{ " .. table.concat(parts, ", ") .. " }"
  elseif value_type == "string" then
    return string.format("%q", value)
  elseif value_type == "function" then
    -- A parked option function: re-set functions are told apart by the
    -- option patch generation the wrapper reads, not by this signature.
    return "fn"
  elseif value == nil then
    return "null"
  end
  return tostring(value)
end

-- Width, wrapping and tab expansion are rb.ui.text, which measures the way the
-- terminal painter does (grapheme clusters, wide glyphs, combining marks).

-- Expand tab characters to spaces using visual column positions.
local function expand_tabs(s, tabstop)
  local ts = tabstop or 4
  local result = {}
  local col = 0
  for _, cp in utf8.codes(s) do
    if cp == 0x09 then
      local spaces = ts - (col % ts)
      result[#result + 1] = string.rep(" ", spaces)
      col = col + spaces
    else
      local ch = utf8.char(cp)
      result[#result + 1] = ch
      col = col + rb.ui.text.width(ch)
    end
  end
  return table.concat(result)
end

-- Word-aware wrap of plain text into rows of strings: break at whitespace
-- where possible, only break inside a token when the token itself is wider
-- than `width` (URLs, paths). Whitespace at a row break is dropped, and so is
-- trailing whitespace on a row.
local function wrap_lines(text, width)
  local rows = rb.ui.text.wrap_plain(tostring(text or ""), math.max(1, tonumber(width) or 1))
  for i = 1, #rows do
    rows[i] = rows[i]:gsub("%s+$", "")
  end
  return rows
end

local function append_wrapped_rows(rows, text, style, width)
  for _, row in ipairs(wrap_lines(text, width)) do
    rows[#rows + 1] = line_node(row, style)
  end
end

-- Word-wrap a list of styled spans while preserving each span's style: a
-- connector glyph, a bold tool name, and dim output can share one line and keep
-- their distinct colors. Each returned row is a list of { text =, style = }
-- spans.
local function wrap_spans(spans, width, fallback_style)
  local input = {}
  for i, span in ipairs(spans or {}) do
    input[i] = { text = tostring(span.text or ""), style = span.style or fallback_style }
  end
  -- A line that opens with a gutter (indentation, a bullet, a connector and
  -- the like) and goes on with text wraps under that text, so a long path
  -- does not fall back to the left edge.
  local hang = 0
  local first = input[1]
  if first and #input > 1 and not first.text:find("%w") then
    hang = rb.ui.text.width(first.text)
  end
  return (rb.ui.text.wrap(input, math.max(1, tonumber(width) or 1), { hang = hang }))
end

local function fallback_title(block)
  if block.summary and block.summary ~= "" then
    return block.summary
  end
  if block.name and block.name ~= "" then
    return block.name
  end
  return "unknown content block"
end

local function fallback_detail(block)
  local detail = block.text or block.thinking or block.body or ""
  if detail == "" and block.output ~= nil then
    detail = encode_value(block.output)
  end
  if detail == "" and block.payload ~= nil then
    detail = encode_value(block.payload)
  end
  return detail ~= "" and detail or "(no preview)"
end

local append_render_node_rows
local function append_render_node_rows_inner(rows, node, width, fallback_style)
  if type(node) ~= "table" then
    return false
  end

  local kind = node.kind
  -- Rows a renderer has already laid out at this width (Markdown). They are
  -- taken as they are, not wrapped again.
  if kind == "vstack" and node.wrapped == true then
    for _, child in ipairs(node.children or {}) do
      rows[#rows + 1] = child
    end
    return true
  end

  if kind == "text" then
    append_wrapped_rows(rows, node.text or "", node.style or fallback_style or "body", width)
    return true
  end

  if kind == "line" then
    local wrapped = wrap_spans(node.spans or {}, width, fallback_style or "body")
    for _, row_spans in ipairs(wrapped) do
      if #row_spans == 0 then
        rows[#rows + 1] = line_node("", fallback_style or "body")
      else
        rows[#rows + 1] = { kind = "line", spans = row_spans, style = node.style }
      end
    end
    return true
  end

  if kind == "card" then
    if node.title and node.title ~= "" then
      append_wrapped_rows(rows, node.title, node.style or fallback_style or "body.dim", width)
      if rows.title_rows == 0 then rows.title_rows = #rows end
    end
    for _, meta in ipairs(node.meta or {}) do
      append_render_node_rows(rows, meta, width, node.style or fallback_style)
    end
    for _, child in ipairs(node.children or {}) do
      append_render_node_rows(rows, child, width, node.style or fallback_style)
    end
    return true
  end

  if kind == "vstack" or kind == "hstack" then
    for _, child in ipairs(node.children or {}) do
      append_render_node_rows(rows, child, width, fallback_style)
    end
    return true
  end

  if kind == "list" then
    for _, item in ipairs(node.items or {}) do
      append_render_node_rows(rows, item, width, fallback_style)
    end
    return true
  end

  if kind == "table" then
    local header = {}
    for _, cell in ipairs(node.headers or {}) do
      header[#header + 1] = tostring(cell.text or "")
    end
    if #header > 0 then
      append_wrapped_rows(rows, table.concat(header, " "), node.style or fallback_style or "body", width)
    end
    for _, row in ipairs(node.rows or {}) do
      local cells = {}
      for _, cell in ipairs(row) do
        cells[#cells + 1] = tostring(cell.text or "")
      end
      append_wrapped_rows(rows, table.concat(cells, " "), node.style or fallback_style or "body", width)
    end
    return true
  end

  if kind == "tree" then
    local label = node.label or {}
    append_wrapped_rows(rows, label.text or "", label.style or fallback_style or "body", width)
    for _, child in ipairs(node.children or {}) do
      local child_label = child.label or {}
      append_wrapped_rows(rows, child_label.text or "", child_label.style or fallback_style or "body", width)
    end
    return true
  end

  if kind == "json" then
    append_wrapped_rows(rows, encode_value(node.value), node.style or fallback_style or "body.dim", width)
    return true
  end

  if kind == "gauge" then
    append_wrapped_rows(rows, tostring(node.label or ""), node.style or fallback_style or "body", width)
    return true
  end

  return false
end

-- The rows laid out from a node keep its `src` tag, so `/inspect` still
-- names the hook that drew them after the node is flattened into rows.
append_render_node_rows = function(rows, node, width, fallback_style)
  local before = #rows
  local ok = append_render_node_rows_inner(rows, node, width, fallback_style)
  if type(node) == "table" and type(node.src) == "string" then
    for index = before + 1, #rows do
      local row = rows[index]
      if type(row) == "table" and row.src == nil then
        row.src = node.src
      end
    end
  end
  return ok
end

-- Shallow-clone a ctx table and attach a per-block `fold` descriptor so the
-- tool/thinking renderers can collapse or expand without the transcript loop
-- mutating the shared ctx.
local function ctx_with_fold(ctx, fold, tool_status, result)
  local copy = {}
  if type(ctx) == "table" then
    for key, value in pairs(ctx) do
      copy[key] = value
    end
  end
  copy.fold = fold
  copy.tool_status = tool_status
  -- The tool_use renderer reads what the call returned, such as a diff.
  copy.result = result
  return copy
end

-- The fold_type for a foldable tool, or nil if the tool isn't foldable.
local function tool_fold_type(name)
  local n = tostring(name or "")
  return FOLD_TOOL_TYPES[n] and n or nil
end

-- ── The transcript surface: role chrome ────────────────────────────────────
--
-- Assistant prose is prefixed, so agent output stays attributable even
-- mid-turn (after tool rounds):
--   ● first wrapped line
--     continuation lines indented beneath it
-- The chrome — the prefix spans, the band, the padding, the gutter's
-- glyphs, the spacing — is the transcript surface's: the options live under
-- `rb.opt.ui.transcript` (declared in runtime/ui/options/transcript.json)
-- and the `transcript.role` hook decorates them per message
-- (runtime/doc/surfaces.md). A message's decoration is resolved once and
-- baked into its cached rows; the streaming tail takes it once per frame.
-- The content stays with the `content.*` renderers: the panel hands them
-- the width that is left after the prefix.

rb.ui.surface.define("transcript", {
  version = 1,
  groups = {
    "user", "user.prefix", "user.band",
    "assistant", "assistant.prefix", "assistant.band",
    "system", "glyph",
    "thinking", "thinking.label",
    "gutter.cursor", "cursor.line",
    "queued",
    "scrollbar", "scrollbar.thumb",
  },
  hooks = {
    role = { class = "row", keys = { "user", "assistant", "thinking" } },
  },
  replace = true,
})

-- What the option file declares, as the built-in's per-field fallback: a
-- patch can replace one role's table wholesale, and the fields it left out
-- keep their defaults.
local ROLE_FIELDS = {
  user = { prefix = "❯ ", continuation = "  " },
  assistant = { prefix = "● ", continuation = "  " },
  thinking = { prefix = "  " },
}

-- An option field a hook or a patch left in an unusable shape (a parked
-- function nested under a table key is its marker table, not a value) reads
-- as its fallback.
local function opt_string(opts, key, fallback)
  local value = opts and opts[key]
  if type(value) == "string" then
    return value
  end
  return fallback
end

local function opt_count(opts, key, fallback)
  local value = tonumber(opts and opts[key])
  if value == nil then
    return fallback
  end
  return math.max(0, math.min(16, math.floor(value + 0.5)))
end

local function opt_flag(opts, key, fallback)
  local value = opts and opts[key]
  if type(value) == "boolean" then
    return value
  end
  return fallback
end

-- A span list a hook or the built-in produced: a plain string becomes one
-- span under `style`, a table is taken as spans, anything else is empty.
local function as_spans(value, style)
  if type(value) == "string" then
    return { { text = value, style = style } }
  end
  if type(value) == "table" then
    return value
  end
  return {}
end

local function spans_width(spans)
  local width = 0
  for _, span in ipairs(spans or {}) do
    width = width + rb.ui.text.width(tostring(span.text or ""))
  end
  return width
end

-- Clip a span list to `limit` columns: spans that fit go as they are, the
-- first that does not is cut by codepoint with an ellipsis, the rest drop.
-- A list that fits comes back as it is.
local function clip_spans(spans, limit)
  local width = spans_width(spans)
  if width <= limit then
    return spans
  end
  local out, used = {}, 0
  for _, span in ipairs(spans) do
    local text = tostring(span.text or "")
    local w = rb.ui.text.width(text)
    if w == 0 then
      out[#out + 1] = span
    elseif used + w <= limit - 1 then
      out[#out + 1] = span
      used = used + w
    else
      local room = limit - 1 - used
      if room > 0 then
        local kept, cells = {}, 0
        for _, cp in utf8.codes(text) do
          local ch = utf8.char(cp)
          local cw = rb.ui.text.width(ch)
          if cells + cw > room then
            break
          end
          kept[#kept + 1] = ch
          cells = cells + cw
        end
        kept[#kept + 1] = "…"
        out[#out + 1] = { text = table.concat(kept), style = span.style }
      end
      break
    end
  end
  return out
end

-- The band a decoration asks for: a group name, `true` for the role's own
-- band group, anything else for none.
local function band_group(role, band)
  if band == true then
    return "ui.transcript." .. role .. ".band"
  end
  if type(band) == "string" and band ~= "" then
    return band
  end
  return nil
end

-- The built-in decoration of one role, from the resolved `roles` options:
-- the option strings become spans under the role's prefix group, the
-- boolean band becomes the role's band group. `roles` is what
-- `rb.ui.surface.opt` resolved for this message, so a function option has
-- already run.
local function builtin_role_decoration(role, roles)
  local opts = (roles and roles[role]) or {}
  local fields = ROLE_FIELDS[role] or {}
  if role == "thinking" then
    local prefix = opt_string(opts, "prefix", fields.prefix)
    return {
      prefix = { { text = prefix, style = "ui.transcript.thinking" } },
      continuation = { { text = prefix, style = "ui.transcript.thinking" } },
      band = nil,
      padding_top = 0,
      padding_bottom = 0,
    }
  end
  return {
    prefix = {
      { text = opt_string(opts, "prefix", fields.prefix), style = "ui.transcript." .. role .. ".prefix" },
    },
    continuation = {
      { text = opt_string(opts, "continuation", fields.continuation), style = "ui.transcript." .. role .. ".prefix" },
    },
    band = opt_flag(opts, "band", role == "user") and ("ui.transcript." .. role .. ".band") or nil,
    padding_top = opt_count(opts, "padding_top", 0),
    padding_bottom = opt_count(opts, "padding_bottom", 0),
  }
end

-- Whether a hook's answer has the shape the rows are built from: prefix and
-- continuation a string or a list of `{ text, style }` spans, band a
-- boolean or a group name, the paddings numbers. A bad shape would fail in
-- the node parser, outside the wrapper, with no built-in under it.
local function spans_ok(value)
  if value == nil or type(value) == "string" then
    return true
  end
  if type(value) ~= "table" then
    return false
  end
  for _, span in ipairs(value) do
    if type(span) ~= "table"
      or (span.text ~= nil and type(span.text) ~= "string")
      or (span.style ~= nil and type(span.style) ~= "string") then
      return false
    end
  end
  return true
end

local function decoration_ok(deco)
  local band = deco.band
  return spans_ok(deco.prefix)
    and spans_ok(deco.continuation)
    and (band == nil or type(band) == "boolean" or type(band) == "string")
    and (deco.padding_top == nil or type(deco.padding_top) == "number")
    and (deco.padding_bottom == nil or type(deco.padding_bottom) == "number")
end

-- Resolve one role's decoration through the surface's hook: the built-in
-- answers from the options, a hook may rewrite any field (a string prefix
-- becomes a span under the role's prefix group), and a hook that fails
-- draws the built-in. The wrapper caches hooked results on the vm.
local function role_decoration(role, vm, width, roles)
  local deco = rb.ui.hook.call("transcript.role", role, vm, function(_vm, _ctx)
    return builtin_role_decoration(role, roles)
  end, width)
  if type(deco) ~= "table" or not decoration_ok(deco) then
    deco = builtin_role_decoration(role, roles)
  end
  local style = role == "thinking" and "ui.transcript.thinking"
    or ("ui.transcript." .. role .. ".prefix")
  -- Leave a content cell even when a prefix is wider than the viewport.
  local limit = math.max(0, width - 1)
  local prefix = clip_spans(as_spans(deco.prefix, style), limit)
  local continuation = clip_spans(as_spans(deco.continuation, style), limit)
  return {
    prefix = prefix,
    continuation = continuation,
    band = band_group(role, deco.band),
    padding_top = opt_count(deco, "padding_top", 0),
    padding_bottom = opt_count(deco, "padding_bottom", 0),
    content_width = math.max(1, width - math.max(spans_width(prefix), spans_width(continuation))),
  }
end

-- The vm the `transcript.role` hook and the surface's function options see:
-- plain data only, so the wrapper can hash it. `index` counts messages from
-- 1; the streaming tail is the message the turn is still writing, so it has
-- no id and the assistant's role.
local function message_vm(msg, index, ctx, streaming, turn)
  local state = ctx and ctx.state or {}
  local transcript = state.transcript or {}
  local child = msg and msg.id ~= nil and transcript.child_start_notices
    and transcript.child_start_notices[msg.id] or nil
  local run = child and state.runs and state.runs.by_id
    and state.runs.by_id[child] or nil
  return {
    v = 1,
    role = string.lower(tostring(msg and msg.role or "unknown")),
    message_id = msg and msg.id or nil,
    index = index,
    agent = run and run.alias or nil,
    model = (run and run.model) or (state.model and state.model.current) or nil,
    created_at = msg and msg.created_at or nil,
    streaming = streaming == true,
    turn = turn,
  }
end

-- The turn number the vm reports: the streaming tail is the turn after the
-- last one the ledger booked; a committed message names the booked count.
local function vm_turn(state, streaming)
  local cost = state and state.cost
  local count = type(cost) == "table" and type(cost.turns) == "table" and #cost.turns or 0
  if streaming then
    return count + 1
  end
  return count > 0 and count or nil
end

-- One message's chrome: the surface's options resolved for its vm (the
-- role decoration resolves lazily, on the first block that needs it) and
-- the spacing between messages. Everything here is baked into the
-- message's cached rows, so it is resolved once per message, never per
-- frame.
local function message_chrome(vm)
  local spacing = frame_spacing or rb.ui.surface.opt("transcript", "spacing", vm) or {}
  local between = tonumber(spacing.between_messages)
  if between == nil then
    between = 1
  end
  return {
    roles = frame_roles or rb.ui.surface.opt("transcript", "roles", vm) or {},
    spacing = math.max(0, math.min(8, math.floor(between + 0.5))),
    deco = {},
  }
end

-- The decoration of one role for this render, memoized per role on the
-- chrome table the ctx carries (one chrome per message render, one per
-- streaming frame).
local function decoration_of(ctx, width, role)
  local chrome = ctx.chrome
  if chrome == nil then
    return role_decoration(role, ctx.vm or {}, width, nil)
  end
  local deco = chrome.deco[role]
  if deco == nil then
    deco = role_decoration(role, ctx.vm or {}, width, chrome.roles)
    chrome.deco[role] = deco
  end
  return deco
end

-- Blank band rows above or below a message's text: the continuation spans
-- (the streaming tail's carry the gutter) under the band's background.
-- Each row gets its own span list: apply_gutter inserts into it later.
local function padding_rows(out, deco, spans, count)
  for _ = 1, count do
    local row_spans = {}
    for i = 1, #spans do
      row_spans[i] = spans[i]
    end
    out[#out + 1] = { kind = "line", spans = row_spans, style = deco.band }
  end
end

local function ctx_with(ctx, extra)
  local copy = {}
  if type(ctx) == "table" then
    for key, value in pairs(ctx) do
      copy[key] = value
    end
  end
  for key, value in pairs(extra) do
    copy[key] = value
  end
  return copy
end

-- Assistant text as prefixed rows, appended to `out`. The one path for both
-- committed and streaming text, so the commit frame changes nothing: the
-- `content.text` renderer decides how the text looks (Markdown, plain, or
-- whatever a user installed) and the panel adds the prefixes.
--
-- The streaming tail bakes its blank gutter in, so it lines up with
-- committed rows (apply_gutter) and never has to be mutated later.
local function with_gutter(spans)
  local out = { { text = BLANK_GUTTER, style = "body" } }
  for i = 1, #spans do
    out[i + 1] = spans[i]
  end
  return out
end

-- A streaming caller passes `stream`, a Markdown stream state. The stock
-- renderer uses it to lay out only the tail block and answers with rows that
-- carry their prefix already (`prefixed`). Any other renderer ignores it and
-- renders the whole text, exactly as it will once committed.
local function append_assistant_text_rows(out, text, width, ctx, stream)
  local deco = decoration_of(ctx, width, "assistant")
  local first, rest, pad = deco.prefix, deco.continuation, deco.continuation
  if stream then
    first, rest, pad = with_gutter(deco.prefix), with_gutter(deco.continuation),
      with_gutter(deco.continuation)
  end
  local start = #out + 1
  padding_rows(out, deco, pad, deco.padding_top)
  local content = {}
  local extra = { role = "assistant", width = deco.content_width }
  if stream then
    extra.stream = { state = stream, first = first, rest = rest }
  end
  local ok, node = pcall(rb.ui.renderer.render, "content.text", { type = "text", text = text }, ctx_with(ctx, extra))
  if ok and type(node) == "table" and node.prefixed == true and node.kind == "vstack" then
    for _, row in ipairs(node.children or {}) do
      out[#out + 1] = row
    end
  else
    if not (ok and node and append_render_node_rows(content, node, deco.content_width, "body")) then
      -- A renderer that errors must not take the transcript down with it.
      content = {}
      append_wrapped_rows(content, text, "body", deco.content_width)
    end
    rb.ui.markdown.prefix_rows(content, first, rest, out)
  end
  padding_rows(out, deco, pad, deco.padding_bottom)
  if deco.band then
    for i = start, #out do
      -- Stream rows can be cached by Markdown: don't mutate those objects.
      local row = ctx_with(out[i], { style = deco.band })
      out[i] = row
    end
  end
  return ok
end

-- A notice from the client or the daemon (a command's answer, a failure). An
-- "error:" lead is told from the rest, and an indented line, an entry of a
-- list, wraps under its own text.
local function append_system_text_rows(rows, text, width)
  local first_row = true
  for line in (tostring(text or "") .. "\n"):gmatch("(.-)\n") do
    local indent = #line:match("^ *")
    local hang = indent > 0 and indent + 2 or 0
    local wrapped = rb.ui.text.wrap({ { text = line, style = "body" } }, math.max(1, width), { hang = hang })
    for _, spans in ipairs(wrapped) do
      local lead = first_row and spans[1] and spans[1].text:match("^error:")
      if lead then
        spans[1] = { text = spans[1].text:sub(#lead + 1), style = "body" }
        table.insert(spans, 1, { text = lead, style = "status.err" })
      end
      first_row = false
      rows[#rows + 1] = #spans == 0 and line_node("", "body") or { kind = "line", spans = spans }
    end
  end
end

-- A user message can be a pasted file or log of several megabytes. Wrapping
-- all of it would run past the panel's render deadline, so the band shows
-- the head of an oversized message and says how much it left out. The model
-- still received every byte.
local USER_TEXT_MAX_LINES = 1000
local USER_TEXT_MAX_BYTES = 64 * 1024

local function format_bytes(n)
  if n >= 1024 * 1024 then
    return string.format("%.1f MB", n / (1024 * 1024))
  elseif n >= 1024 then
    return string.format("%.1f KB", n / 1024)
  end
  return string.format("%d bytes", n)
end

-- Returns the text to show and, when part of it was cut, a note on the rest.
local function clip_user_text(text)
  text = tostring(text or "")
  local kept = 0      -- whole lines kept
  local kept_end = 0  -- last byte of the last line kept
  local pos = 1
  while true do
    local nl = text:find("\n", pos, true)
    local line_end = (nl or (#text + 1)) - 1
    if kept >= USER_TEXT_MAX_LINES or line_end > USER_TEXT_MAX_BYTES then
      break
    end
    kept = kept + 1
    kept_end = line_end
    if not nl then
      return text, nil
    end
    pos = nl + 1
  end

  local shown
  if kept > 0 then
    shown = text:sub(1, kept_end)
  else
    -- The first line alone is over the byte limit: cut it between two
    -- characters, not inside one.
    local cut = USER_TEXT_MAX_BYTES
    while cut > 0 do
      local b = text:byte(cut + 1)
      if not b or b < 0x80 or b >= 0xC0 then
        break
      end
      cut = cut - 1
    end
    shown = text:sub(1, cut)
  end

  local _, newlines = text:gsub("\n", "\n")
  local hidden_lines = newlines + 1 - math.max(kept, 1)
  local hidden = format_bytes(#text - #shown)
  if hidden_lines > 0 then
    return shown, string.format("… %d more %s (%s) not shown",
      hidden_lines, hidden_lines == 1 and "line" or "lines", hidden)
  end
  return shown, string.format("… %s more not shown", hidden)
end

-- Render a user text block as a full-width tinted band:
--   ❯ first wrapped line          (row bg = ui.transcript.user.band)
--     continuation lines
-- The band is what separates "you" from "the agent" at a glance — user
-- input gets a raised background across the whole panel width, assistant
-- output stays flat with ● bullets.
local function append_user_text_rows(body, text, width, ctx)
  local shown, note = clip_user_text(text)
  local deco = decoration_of(ctx, width, "user")
  local first, rest = deco.prefix, deco.continuation
  padding_rows(body, deco, rest, deco.padding_top)
  for idx, row in ipairs(wrap_lines(shown, deco.content_width)) do
    local head = idx == 1 and first or rest
    local spans = {}
    for i = 1, #head do
      spans[i] = head[i]
    end
    spans[#spans + 1] = { text = row, style = "body" }
    body[#body + 1] = { kind = "line", style = deco.band, spans = spans }
  end
  if note then
    local spans = {}
    for i = 1, #rest do
      spans[i] = rest[i]
    end
    spans[#spans + 1] = { text = rb.ui.text.ellipsize(note, deco.content_width), style = "body.dim" }
    body[#body + 1] = { kind = "line", style = deco.band, spans = spans }
  end
  padding_rows(body, deco, rest, deco.padding_bottom)
end

-- One blank row between rendered blocks inside a message, so a tool call
-- plus its ⎿ result reads as one contained unit, visually separate from
-- the prose or tool call before it.
local function block_gap(body)
  if #body > 0 then
    body[#body + 1] = spacer(1)
  end
end

-- The tool calls the auto reviewer is judging, as a set of ids.
local function reviewing_ids(ctx)
  local reviewing = ctx and ctx.state and ctx.state.transcript and ctx.state.transcript.reviewing
  local set = {}
  if type(reviewing) == "table" then
    for _, id in ipairs(reviewing) do
      set[tostring(id)] = true
    end
  end
  return set
end

-- Render one block into `body`, recording any navigable foldable card it
-- produces via `emit_item`. `emit_item(item)` receives an item with
-- buffer-relative `first`/`last` (1-based, inclusive) row offsets, already
-- carrying the effective fold metadata. Returns nothing; appends rows to body.
local function append_block_rows(body, block, width, ctx, results, call_ids, folds, emit_item, msg_id, block_index, role)
  local block_type = tostring(block.type or "text")
  local reviewing = reviewing_ids(ctx)
  -- Steering context is model-only scaffolding, not a user message or note.
  if block_type == "reminder" and block.kind == "steering_context" then return end

  -- A tool_result whose call exists is rendered inline under that call
  -- (see the tool_use branch below), so skip it here. An orphan result
  -- (no matching call) falls through and still renders in place.
  if block_type == "tool_result" and call_ids and block.tool_use_id
    and call_ids[block.tool_use_id] then
    return
  end

  -- Assistant prose: prefixed, so agent output stays attributable even
  -- mid-turn (after tool rounds). Bypasses the content.text renderer —
  -- the prefix needs to wrap with the panel's width, which renderers
  -- don't see.
  if block_type == "text" and role == "assistant" then
    if is_blank(block.text) then
      return
    end
    block_gap(body)
    append_assistant_text_rows(body, block.text, width, ctx)
    return
  end

  -- User prose: full-width tinted band with a ❯ prompt prefix.
  if block_type == "text" and role == "user" then
    if is_blank(block.text) then
      return
    end
    block_gap(body)
    append_user_text_rows(body, block.text, width, ctx)
    return
  end

  -- Notices: client and daemon text, not the model's.
  if block_type == "text" and role == "system" then
    if is_blank(block.text) then
      return
    end
    block_gap(body)
    append_system_text_rows(body, block.text, width)
    return
  end

  -- Foldable thinking card: its own navigable item, keyed message:block.
  -- Its rows carry the thinking prefix (roles.thinking.prefix, through the
  -- transcript.role hook) and its words come from roles.thinking, which the
  -- panel resolved with the message's vm and hands the renderer in
  -- ctx.thinking.
  if block_type == "thinking" then
    if is_blank(block.text or block.thinking or "") then
      return
    end
    block_gap(body)
    local fold_id = tostring(msg_id or "?") .. ":" .. tostring(block_index)
    local open = effective_open(folds, fold_id, "thinking")
    local fold = { foldable = true, open = open, fold_type = "thinking" }
    local deco = decoration_of(ctx, width, "thinking")
    local before = #body
    local block_ctx = ctx_with_fold(ctx, fold)
    block_ctx.thinking = (ctx.chrome and ctx.chrome.roles and ctx.chrome.roles.thinking) or {}
    block_ctx.width = deco.content_width
    local node = rb.ui.renderer.render("content.thinking", block, block_ctx)
    local card_rows = { title_rows = 0 }
    if node and append_render_node_rows(card_rows, node, deco.content_width, "body") then
      padding_rows(body, deco, deco.continuation, deco.padding_top)
      rb.ui.markdown.prefix_rows(card_rows, deco.prefix, deco.continuation, body)
      padding_rows(body, deco, deco.continuation, deco.padding_bottom)
      emit_item({
        item_id = fold_id,
        foldable = true,
        fold_id = fold_id,
        fold_type = "thinking",
        open = open,
        first = before + 1,
        last = #body,
      })
      -- The card heading is decoration. Searching for "thinking" should
      -- select that word in the trace instead of its disclosure label.
      return before + deco.padding_top + card_rows.title_rows
    end
    append_wrapped_rows(body, fallback_title(block), "body.dim", width)
    append_wrapped_rows(body, fallback_detail(block), "body.dim", width)
    return
  end

  -- Compaction boundary: a full-width divider with the summary folded under
  -- it (closed by default), its own navigable item like a thinking card.
  if block_type == "compaction" then
    block_gap(body)
    local fold_id = tostring(msg_id or "?") .. ":" .. tostring(block_index)
    local open = effective_open(folds, fold_id, "compaction")
    local fold = { foldable = true, open = open, fold_type = "compaction" }
    local block_ctx = ctx_with_fold(ctx, fold)
    block_ctx.width = width
    local before = #body
    local node = rb.ui.renderer.render("content.compaction", block, block_ctx)
    if node and append_render_node_rows(body, node, width, "body") then
      emit_item({
        item_id = fold_id,
        foldable = true,
        fold_id = fold_id,
        fold_type = "compaction",
        open = open,
        first = before + 1,
        last = #body,
      })
      return
    end
    append_wrapped_rows(body, fallback_title(block), "body.dim", width)
    return
  end

  -- tool_use: may be a foldable card (read_file/shell/edit_file). The call
  -- and its result render together as one navigable item.
  if block_type == "tool_use" then
    if block.name == "preview_excalidraw" then
      local result = results and block.id and results[block.id]
      local label = "Rendering diagram draft…"
      if result then
        if result.is_error then
          label = "Diagram preview failed"
        elseif result.images and #result.images > 0 then
          label = "Diagram preview sent for visual review"
        else
          label = "Diagram preview unavailable"
        end
      end
      append_wrapped_rows(body, label, "body.dim", width)
      return
    end
    block_gap(body)
    local fold_type = tool_fold_type(block.name)
    local fold = nil
    local open = true
    if fold_type and block.id then
      open = effective_open(folds, block.id, fold_type)
      fold = { foldable = true, open = open, fold_type = fold_type }
    end
    -- Result status colors the header glyph: pending (still running or
    -- awaiting approval), reviewing (the auto reviewer judges it), ok, or
    -- err.
    local tool_status = "pending"
    local result = results and block.id and results[block.id] or nil
    if result then
      tool_status = (result.is_error == true) and "err" or "ok"
    elseif block.id and reviewing[block.id] then
      tool_status = "reviewing"
    end
    local before = #body
    local block_ctx = ctx_with_fold(ctx, fold, tool_status, result)
    block_ctx.width = width
    local node = rb.ui.renderer.render("content.tool_use", block, block_ctx)
    if node and append_render_node_rows(body, node, width, "body") then
      if result then
        local rnode
        if not (ctx.group_launch_success and not open) then
          rnode = rb.ui.renderer.render(
            "content.tool_result", result, ctx_with(ctx_with_fold(ctx, fold), { inline_tool = true }))
        end
        if rnode then
          append_render_node_rows(body, rnode, width, "body")
        end
        -- The pictures the result carries, one chip each.
        if result.is_error ~= true and type(result.images) == "table" then
          for _, image in ipairs(result.images) do
            local inode = rb.ui.renderer.render("content.image", image, ctx)
            if inode then
              append_render_node_rows(body, inode, width, "body")
            end
          end
        end
      end
      if fold then
        emit_item({
          item_id = block.id,
          foldable = true,
          fold_id = block.id,
          fold_type = fold_type,
          open = open,
          first = before + 1,
          last = #body,
        })
      end
      return
    end
    append_wrapped_rows(body, fallback_title(block), "body.dim", width)
    append_wrapped_rows(body, fallback_detail(block), "body.dim", width)
    return
  end

  -- Non-foldable block: render normally (no item emitted here; the message's
  -- plain text run is tracked at the message level).
  local kind_key = "content." .. block_type
  local node = nil
  if rb.ui.renderer and rb.ui.renderer.render then
    node = rb.ui.renderer.render(kind_key, block, ctx_with(ctx, { width = width, role = role }))
  end
  if node and append_render_node_rows(body, node, width, "body") then
    return
  end
  append_wrapped_rows(body, fallback_title(block), "body.dim", width)
  append_wrapped_rows(body, fallback_detail(block), "body.dim", width)
end

-- Only a confirmed launch can lose its redundant collapsed result. Unknown
-- payloads and errors stay on the ordinary result path, including own cards.
local function launch_success(result)
  if not result or result.is_error == true then return false end
  local text = result.output or result.content
  if type(text) ~= "string" then return false end
  text = text:match("^%[harness:[^\n]*\n(.*)$") or text
  local ok, payload = pcall(rb.json.decode, text)
  if ok and type(payload) == "table"
    and type(payload.spawn_id) == "string" and payload.spawn_id ~= ""
    and payload.status == "running" then
    return payload.spawn_id
  end
  return false
end

local function launch_run_end(content, first)
  local last = first - 1
  if grouped_tool(content[first].name) then
    for index = first, #content do
      local block = content[index]
      if block.type ~= "tool_use" or block.name ~= content[first].name or not block.id then break end
      last = index
    end
  end
  return last
end

-- Whether one grouped `spawn` call is a background launch: its input says
-- so, or its result is a launch acknowledgement. A background call whose
-- result is a denial or an unknown payload stays one: it only turns
-- unconfirmed, so an own card cannot swallow it.
local function background_call(block, result)
  if launch_success(result) then return true end
  if type(block.input) == "table" then return block.input.background == true end
  if type(block.input) == "string" then
    return block.input:find('"background"%s*:%s*true') ~= nil
  end
  return false
end

-- Only selected groups prove a synthetic start notice redundant. Never infer
-- identity from the notice text, title, or the run list.
local function grouped_launch_ids(messages, results)
  local ids = {}
  if not group_background_agents then return ids end
  for _, msg in ipairs(messages) do
    if tostring(msg.role):lower() == "assistant" and type(msg.content) == "table" then
      local index = 1
      while index <= #msg.content do
        local last = launch_run_end(msg.content, index)
        if last > index then
          for i = index, last do
            local block = msg.content[i]
            local id = block.name == "spawn"
              and background_call(block, results[block.id])
              and launch_success(results[block.id])
            if id then ids[id] = true end
          end
        end
        index = math.max(index + 1, last + 1)
      end
    end
  end
  return ids
end

local function append_launch_group(body, content, first, last, width, ctx, results, call_ids, folds, emit_item, msg_id)
  local synchronous = not background_call(content[first], results[content[first].id])
  local launched, pending = 0, 0
  for index = first, last do
    local result = results[content[index].id]
    if (synchronous and result and result.is_error ~= true)
      or (not synchronous and launch_success(result)) then launched = launched + 1
    elseif not result then pending = pending + 1 end
  end
  local count = last - first + 1
  local label = tostring(count) .. " background agents"
  if launched == count then label = label .. " launched"
  elseif pending == count then label = label .. " launching"
  else label = label .. " · " .. launched .. " launched, " .. pending .. " launching, "
    .. (count - launched - pending) .. " unconfirmed" end
  if synchronous then
    label = tostring(count) .. " agent calls"
    if launched == count then label = label .. " completed"
    elseif pending ~= count then
      label = label .. " · " .. launched .. " completed, " .. pending .. " pending, "
        .. (count - launched - pending) .. " failed"
    end
  end
  block_gap(body)
  append_wrapped_rows(body, "● " .. label, "body.em", width)
  for index = first, last do
    local block = content[index]
    local result = results[block.id]
    local rows, items = {}, {}
    local launch = background_call(block, result)
    local child_ctx = ctx_with(ctx, {
      grouped_agent_call = true,
      grouped_launch = launch,
      group_launch_success = launch and launch_success(result),
    })
    append_block_rows(rows, block, math.max(1, width - 2), child_ctx, results, call_ids, folds,
      function(item) items[#items + 1] = item end, msg_id, index, "assistant")
    local before = #body
    for row_index, row in ipairs(rows) do
      if row.kind == "line" then
        table.insert(row.spans, 1, { text = row_index == 1 and (index == last and "└ " or "├ ")
          or (index == last and "  " or "│ "), style = "body.dim" })
      end
      body[#body + 1] = row
    end
    for _, item in ipairs(items) do
      item.first, item.last = item.first + before, item.last + before
      emit_item(item)
    end
  end
end

local exploration_tools = { read_file = true, grep = true, glob = true }
local function exploration_run_end(content, first)
  local last = first - 1
  for index = first, #content do
    local block = content[index]
    if block.type ~= "tool_use" or not exploration_tools[block.name] or not block.id then break end
    last = index
  end
  return last
end

-- Keep each call's identity and fold. The shared heading belongs to the first
-- child, so clicking it opens that child's details, never an unrelated call.
local function append_exploration_group(body, content, first, last, width, ctx, results, call_ids, folds, emit_item, msg_id)
  block_gap(body)
  local heading = #body + 1
  local pending, failed = false, false
  for index = first, last do
    local result = results[content[index].id]
    pending = pending or not result
    failed = failed or (result and result.is_error == true)
  end
  append_render_node_rows(body, { kind = "line", spans = {
    { text = "• ", style = "body.dim" },
    { text = (pending and "Exploring" or "Explored") .. (failed and " · error" or ""),
      style = failed and "ui.tool.output.err+body.em" or "body.em" },
  } }, width, "body")
  for index = first, last do
    local rows, items = {}, {}
    append_block_rows(rows, content[index], math.max(1, width - 4), ctx_with(ctx, { exploration_child = true }),
      results, call_ids, folds, function(item) items[#items + 1] = item end, msg_id, index, "assistant")
    local before = #body
    for n, row in ipairs(rows) do
      if row.kind == "line" then
        -- Every child hangs off the shared heading: its first row carries the
        -- connector, its other rows (wrapped continuations included) the
        -- matching indent. No child sits flush left of the tree column.
        table.insert(row.spans, 1, { text = n == 1 and "  └ " or "    ", style = "body.dim" })
      end
      body[#body + 1] = row
    end
    for _, item in ipairs(items) do
      item.first, item.last = item.first + before, item.last + before
      if index == first then item.first = heading end
      emit_item(item)
    end
  end
end

-- Render one message into a fresh rows array and the navigable items it
-- contains. Returns (msg_rows, items). Each item's `first`/`last` are 1-based
-- inclusive offsets into msg_rows. Foldable cards are their own items; the
-- remaining (non-card) rows are grouped into contiguous message items keyed
-- by the message id. Returns (nil, nil) for a message that renders no rows.
local function render_message(msg, index, width, ctx, results, call_ids, folds)
  -- Render the body first into a buffer, collecting foldable-card items with
  -- body-relative offsets. A message whose every block is a consumed
  -- tool_result produces no rows, and must not emit a bare header + spacer.
  local role = string.lower(tostring(msg.role or "unknown"))
  -- The message's chrome — the surface's options for its vm — is resolved
  -- once here and threaded through the ctx every block renderer sees.
  local vm = message_vm(msg, index, ctx, false, vm_turn(ctx and ctx.state, false))
  ctx = ctx_with(ctx, { chrome = message_chrome(vm), vm = vm })
  local body = {}
  local card_items = {}
  local function emit_item(item)
    card_items[#card_items + 1] = item
  end
  if type(msg.content) == "table" then
    -- File-mention blocks are stored first (the model sees file content
    -- before the prompt), but in the transcript they read as attachments
    -- *under* the user's message — so render non-mention blocks in order,
    -- then the mention connector lines beneath.
    local mentions = {}
    local index = 1
    while index <= #msg.content do
      local block = msg.content[index]
      local last = role == "assistant" and launch_run_end(msg.content, index) or index
      local explored = role == "assistant" and exploration_run_end(msg.content, index) or index
      local block_type = tostring(block.type or "")
      if role == "assistant" and explored >= index then
        append_exploration_group(body, msg.content, index, explored, width, ctx, results, call_ids, folds, emit_item, msg.id)
        index = explored
      elseif last > index then
        append_launch_group(body, msg.content, index, last, width, ctx, results, call_ids, folds, emit_item, msg.id)
        index = last
      elseif block_type == "file_mention" or block_type == "resource_mention"
        or block_type == "image" then
        mentions[#mentions + 1] = block
      else
        local before = #body
        local first = append_block_rows(body, block, width, ctx, results, call_ids, folds,
          emit_item, msg.id, index, role)
        -- Search counts occurrences in source order, even if the previous
        -- block (e.g. folded thinking) did not paint all its text.
        if (#msg.content > 1 or first) and #body > before then
          body.blocks = body.blocks or {}
          body.blocks[index] = { s = first or before, e = #body }
        end
      end
      index = index + 1
    end
    for _, block in ipairs(mentions) do
      append_block_rows(body, block, width, ctx, results, call_ids, folds, emit_item, msg.id, "mention", role)
    end
  elseif type(msg.content) == "string" then
    if role == "assistant" then
      append_assistant_text_rows(body, msg.content, width, ctx)
    elseif role == "user" then
      append_user_text_rows(body, msg.content, width, ctx)
    elseif role == "system" then
      append_system_text_rows(body, msg.content, width)
    else
      append_wrapped_rows(body, msg.content, "body", width)
    end
  end

  if #body == 0 then
    return nil, nil
  end

  -- Extend the user band to the message's non-text rows too (slash-command
  -- lines, file-mention connectors), so the whole user turn reads as one
  -- tinted block. Rows that already set a row style (cursor line) keep it.
  if role == "user" then
    local band = decoration_of(ctx, width, "user").band
    if band then
      for _, row in ipairs(body) do
        if type(row) == "table" and row.kind == "line" and row.style == nil then
          row.style = band
        end
      end
    end
  end

  -- The spacing between messages (rb.opt.ui.transcript.spacing), as one
  -- spacer row slot each.
  local msg_rows = body
  local body_len = #msg_rows
  for i = 1, ctx.chrome.spacing do
    msg_rows[body_len + i] = spacer(1)
  end

  -- Mark card-covered rows so the leftover (non-card) rows can be grouped
  -- into message-level items.
  local covered = {}
  local items = {}
  for _, item in ipairs(card_items) do
    for r = item.first, item.last do
      covered[r] = true
    end
  end

  -- Group contiguous uncovered rows (excluding the trailing spacer) into
  -- foldable=false message items.
  local run_start = nil
  local function flush_run(run_end)
    if run_start then
      items[#items + 1] = {
        item_id = tostring(msg.id or ("row:" .. run_start)),
        foldable = false,
        first = run_start,
        last = run_end,
      }
      run_start = nil
    end
  end
  for r = 1, #msg_rows do
    if r > body_len or covered[r] then
      flush_run(r - 1)
    else
      run_start = run_start or r
    end
  end
  flush_run(#msg_rows)

  -- Re-merge into top-to-bottom order: message runs and cards interleave by
  -- their first-row offset.
  for _, item in ipairs(card_items) do
    items[#items + 1] = item
  end
  table.sort(items, function(a, b)
    return a.first < b.first
  end)

  return msg_rows, items
end


local function normalized_streaming_tool_use(block)
  local normalized = {}
  for key, value in pairs(block or {}) do
    normalized[key] = value
  end
  if normalized.type == nil then
    normalized.type = "tool_use"
  end
  if normalized.input == nil and normalized.args ~= nil then
    normalized.input = normalized.args
  end
  if normalized.status == nil then
    normalized.status = "pending"
  end
  return normalized
end

local function spinner_frame(state)
  -- The runtime's one spinner clock (`rb.opt.ui.spinner`) puts the frame
  -- that shows now in `state.ui.spinner` on every redraw; the panel keeps
  -- no frames of its own.
  local ui = state and state.ui
  local frame = ui and ui.spinner
  if type(frame) == "string" and frame ~= "" then
    return frame
  end
  return "⠋"
end

local function streaming_approval_pending(ctx)
  local state = ctx and ctx.state
  local approval = state and state.approval
  if type(approval) ~= "table" then
    return false
  end
  return type(approval.batch) == "table" and next(approval.batch) ~= nil
end

-- The blank nav gutter is baked in as span 1 of every streaming row (see
-- with_gutter and make_streaming_thinking_row), so it lines up with
-- committed rows (apply_gutter) and never has to be mutated later.
local function make_streaming_thinking_row(line, _is_first)
  return {
    kind = "line",
    spans = {
      { text = BLANK_GUTTER, style = "body" },
      { text = line, style = "body.dim" },
    },
  }
end

-- Animate only the current block. Older blocks, including a thought
-- followed by a text response, settle into their ordinary folded cards.
local preview
local function append_streaming_thinking_line(streamed, block, width, ctx, active)
  if is_blank(block.text or "") then
    return true
  end
  local deco = decoration_of(ctx, width, "thinking")
  local block_ctx = ctx_with_fold(ctx, { foldable = true, open = false, fold_type = "thinking" })
  block_ctx.thinking = (ctx.chrome and ctx.chrome.roles and ctx.chrome.roles.thinking) or {}
  block_ctx.width = deco.content_width
  if active then
    local session = ctx.state and ctx.state.session_id
    if not preview or preview.session ~= session or preview.active ~= active then
      preview = { session = session, active = active }
    end
    block_ctx.preview = preview
  end
  local ok, node = pcall(rb.ui.renderer.render, "content.thinking", block, block_ctx)
  local card_rows = {}
  if not (ok and node and append_render_node_rows(card_rows, node, deco.content_width, "body")) then
    return false
  end
  block_gap(streamed)
  local before = #streamed
  padding_rows(streamed, deco, with_gutter(deco.continuation), deco.padding_top)
  rb.ui.markdown.prefix_rows(card_rows, with_gutter(deco.prefix), with_gutter(deco.continuation), streamed)
  padding_rows(streamed, deco, with_gutter(deco.continuation), deco.padding_bottom)
  return #streamed > before
end

-- Incremental wrap cache for the in-flight streaming blocks (text + thinking).
-- streaming.text/thinking are append-only within a turn, and re-wrapping the
-- whole thing every frame is O(turn length) — the dominant render cost on very
-- large in-progress turns. Word-wrap treats hard lines (\n-separated)
-- independently, so every line before the last newline is stable: its wrapped
-- rows can never change as more text arrives. Cache those finished row nodes
-- (gutter baked in, never mutated) and re-wrap only the trailing partial line
-- each frame — bounded by the current paragraph, not the whole turn.
local stream_cache = {}

-- Return the streaming block's row nodes: cached stable rows (by reference) plus
-- the freshly-wrapped trailing partial line. `make_row(line, is_first)` builds
-- one gutter-baked node. The cache resets in O(1) when the wrap width changes or
-- the text stops extending the cached prefix (turn end / new turn), detected via
-- a shrink below the consumed length or a moved newline boundary.
local function streaming_block_rows(key, text, wrap_width, make_row)
  local c = stream_cache[key]
  if
    c == nil
    or c.width ~= wrap_width
    or #text < c.consumed
    or (c.consumed > 0 and text:byte(c.consumed) ~= 10)
  then
    c = { width = wrap_width, consumed = 0, count = 0, rows = {} }
    stream_cache[key] = c
  end

  -- Absorb any newly-completed hard lines (up to the last newline) into the
  -- stable cache. The backward scan and the per-line splits together touch only
  -- the bytes past the previously-consumed boundary, i.e. the new content.
  local last_nl
  for i = #text, c.consumed + 1, -1 do
    if text:byte(i) == 10 then
      last_nl = i
      break
    end
  end
  if last_nl ~= nil and last_nl > c.consumed then
    local pos = c.consumed + 1
    while pos <= last_nl do
      local nl = text:find("\n", pos, true) or (last_nl + 1)
      local line = text:sub(pos, nl - 1)
      for _, wrapped in ipairs(wrap_lines(line, wrap_width)) do
        c.count = c.count + 1
        c.rows[c.count] = make_row(wrapped, c.count == 1)
      end
      pos = nl + 1
    end
    c.consumed = last_nl
  end

  local out = {}
  for i = 1, c.count do
    out[i] = c.rows[i]
  end
  local partial_rows = wrap_lines(text:sub(c.consumed + 1), wrap_width)
  local n = c.count
  for j = 1, #partial_rows do
    out[n + j] = make_row(partial_rows[j], (n + j) == 1)
  end
  return out
end

-- Render the in-flight streaming block. It must render EXACTLY as it will
-- once committed — same ● text prefixes, same inter-block gaps, same gutter
-- column — or the commit frame visibly re-flows (text jumps when the
-- committed message's decoration arrives). The tail's chrome is resolved
-- once per frame: the turn is still writing the message that will commit,
-- so the vm has no message id and the assistant's role.
local function append_streaming_rows(rows, streaming, width, ctx)
  local before = #rows
  local streamed = {}
  local messages = ctx and ctx.state and ctx.state.transcript
    and ctx.state.transcript.messages or {}
  local vm = message_vm({ role = "assistant" }, #messages + 1, ctx, true,
    vm_turn(ctx and ctx.state, true))
  ctx = ctx_with(ctx, { chrome = message_chrome(vm), vm = vm })

  -- Free a block's wrap cache the moment it stops streaming (turn end / idle),
  -- so the next turn rebuilds from scratch rather than reusing stale rows.
  if not (streaming.text and streaming.text ~= "")
    and not (streaming.thinking and streaming.thinking ~= "") then
    stream_cache = {}
  end

  -- Show the spinner while waiting on the first token AND throughout the
  -- post-tool window (`tools_executing`): the tools run and then the model
  -- infers again before any new content streams. Keeping the spinner up
  -- across that gap is what stops a tool-using turn from looking stalled or
  -- finished mid-turn. A pending approval is excluded — there the turn is
  -- waiting on the user, and the approval modal carries that state.
  -- The last lines of a running tool call sit directly under its card, above
  -- the spinner. The call's result replaces them.
  for _, live in ipairs(streaming.live_output or {}) do
    local node = rb.ui.renderer.render("content.live_output", live, { width = width })
    if node then
      local live_before = #streamed
      append_render_node_rows(streamed, node, width, "body")
      apply_gutter(streamed, live_before + 1, #streamed, false)
    end
  end

  local dispatching = #(streaming.tool_uses or {}) > 0
  local running_tools = #(streaming.pending_tools or {}) > 0
  local reviewing = next(reviewing_ids(ctx)) ~= nil
  -- While a failed request waits to be sent again, the retry block is the
  -- one status: it replaces the spinner, which returns with the request.
  local retrying = type(streaming.retry) == "table"
    and type(rb.ui.live) == "table" and rb.ui.live.get("rb.retry") ~= nil
  if (streaming.waiting or streaming.tools_executing or dispatching) and not retrying
    and not streaming_approval_pending(ctx) then
    local frame = spinner_frame(ctx and ctx.state)
    -- A command with a tail on screen is what runs; else the model works.
    local label = "Thinking..."
    if streaming.compacting then
      label = "Compacting conversation..."
    elseif dispatching then
      label = "Preparing tools..."
    elseif reviewing then
      label = "Reviewing..."
    elseif running_tools then
      label = "Running tools..."
    elseif #(streaming.live_output or {}) > 0 then
      label = "Running..."
    end
    streamed[#streamed + 1] = {
      kind = "line",
      spans = {
        { text = BLANK_GUTTER, style = "body" },
        { text = frame .. " ", style = "ui.transcript.assistant" },
        { text = label, style = "body.dim" },
      },
    }
  end
  -- Older callers may still supply only the aggregate fields. New snapshots
  -- preserve arrival order, including text after a tool and mixed reasoning.
  local blocks = streaming.blocks
  if not blocks or #blocks == 0 then
    blocks = {}
    for _, kind in ipairs({ "thinking", "text" }) do
      if streaming[kind] and streaming[kind] ~= "" then
        blocks[#blocks + 1] = { type = kind, text = streaming[kind] }
      end
    end
    for index in ipairs(streaming.tool_uses or {}) do
      blocks[#blocks + 1] = { type = "tool_use", index = index }
    end
  end
  if thinking_default_open or not blocks[#blocks] or blocks[#blocks].type ~= "thinking" then
    preview = nil
  end
  local function noop_emit() end
  local index = 1
  while index <= #blocks do
    local block = blocks[index]
    local key = block.type .. tostring(index)
    if block.type == "thinking" then
      if not thinking_default_open and append_streaming_thinking_line(streamed, block, width, ctx,
        index == #blocks and (#messages .. ":" .. index)) then
        -- The collapsed line stands in for the block's rows.
        stream_cache[key] = nil
      else
        block_gap(streamed)
        for _, row in ipairs(streaming_block_rows(key, block.text, width, make_streaming_thinking_row)) do
          streamed[#streamed + 1] = row
        end
      end
    elseif block.type == "text" then
      block_gap(streamed)
      stream_cache[key] = stream_cache[key] or rb.ui.markdown.new_stream()
      if not append_assistant_text_rows(streamed, block.text, width, ctx, stream_cache[key]) then
        stream_cache[key] = nil
      end
    elseif block.type == "tool_use" then
      -- Group only adjacent calls: prose is a chronology boundary.
      local calls = {}
      while index <= #blocks and blocks[index].type == "tool_use" do
        local call = (streaming.tool_uses or {})[blocks[index].index]
        if call and call.name ~= "preview_excalidraw" then calls[#calls + 1] = normalized_streaming_tool_use(call) end
        index = index + 1
      end
      index = index - 1
      local call_index = 1
      while call_index <= #calls do
        local tool_before = #streamed
        local last = launch_run_end(calls, call_index)
        local explored = exploration_run_end(calls, call_index)
        if explored >= call_index then
          append_exploration_group(streamed, calls, call_index, explored, width, ctx, {}, {}, {}, noop_emit, nil)
          call_index = explored
        elseif last > call_index then
          append_launch_group(streamed, calls, call_index, last, width, ctx, {}, {}, {}, noop_emit, nil)
          call_index = last
        else
          append_block_rows(streamed, calls[call_index], width, ctx, {}, {}, {}, noop_emit, nil, 0, "assistant")
        end
        apply_gutter(streamed, tool_before + 1, #streamed, false)
        call_index = call_index + 1
      end
    end
    index = index + 1
  end

  if #streamed == 0 then
    return
  end

  for _, row in ipairs(streamed) do
    rows[#rows + 1] = row
  end

  -- Append a block-cursor cell at the tail of the last streaming row,
  -- toggled by `ctx.cursor_on`. The runtime wakes at every 500ms
  -- wall-clock boundary while streaming is on screen and flips the
  -- bool, producing a steady 1Hz blink that does not depend on
  -- terminal SGR-blink support. Copy the row first — the last row may be a
  -- cached stable node, which must never be mutated (nor keep the cell across
  -- frames).
  if #rows > before and ctx and ctx.cursor_on then
    local last = rows[#rows]
    if type(last) == "table" and last.kind == "line" and last.spans then
      local spans = {}
      for i = 1, #last.spans do
        spans[i] = last.spans[i]
      end
      spans[#spans + 1] = { text = " ", style = "ui.transcript.gutter.cursor" }
      rows[#rows] = { kind = "line", style = last.style, spans = spans }
    end
  end
  -- Completed messages already carry one trailing message spacer. Mirror that
  -- shape for every non-empty live tail so prose, reasoning, and tool cards
  -- never sit directly against the statusline before they commit.
  rows[#rows + 1] = spacer(1)
end

-- The live blocks (`rb.ui.live`) under everything that streams: keyed parts
-- that change in place, such as the wait before a request is retried. They
-- are status lines, as the spinner is, so they sit right under the streaming
-- tail, and the run of them ends in the tail's one spacer.
local function append_live_rows(rows, width, ctx, place)
  local live = rb.ui.live
  if type(live) ~= "table" or type(live.nodes) ~= "function" then
    return
  end
  local entries = live.nodes(ctx_with(ctx, { width = width }), place)
  if #entries == 0 then
    return
  end
  -- A status line sits tight under the tail, so the tail's spacer goes. A
  -- box keeps one blank row above it, the tail's own or one added here.
  for _, entry in ipairs(entries) do
    local last = rows[#rows]
    local gap = type(last) == "table" and last.kind == "spacer"
    if type(entry.node) == "table" and entry.node.box then
      if not gap and #rows > 0 then rows[#rows + 1] = spacer(1) end
    elseif gap then
      rows[#rows] = nil
    end
    local before = #rows
    append_render_node_rows(rows, entry.node, width, "body")
    apply_gutter(rows, before + 1, #rows, false)
  end
  rows[#rows + 1] = spacer(1)
end

-- Correlation maps a call id to its result (`results`) and to the index of
-- the message that holds the call (`call_ids`). Results live in a later
-- message than their call; a scan is published only once it completes.
local function new_correlation()
  return {
    results = {}, call_ids = {}, grouped_ids = {}, positions = {},
    next_message = 1, grouping = false, regroup_from = 1,
    -- Lowest message index whose rows a result has changed since a frame
    -- was last built from these maps.
    changed_from = math.huge,
  }
end

-- Record the calls and results of message `index`. Returns false when it
-- repeats an id the scan has already seen: only a full scan knows which
-- occurrence wins, so an append that does this rescans everything.
local function correlate_message(scan, msg, index)
  if msg.id ~= nil then scan.positions[msg.id] = index end
  if type(msg.content) ~= "table" then return true end
  local fresh = true
  for _, block in ipairs(msg.content) do
    if block.type == "tool_result" and block.tool_use_id then
      local id = block.tool_use_id
      fresh = fresh and scan.results[id] == nil
      scan.results[id] = block
      local owner = scan.call_ids[id]
      if owner then
        scan.changed_from = math.min(scan.changed_from, owner)
        scan.regroup_from = math.min(scan.regroup_from, owner)
      end
    elseif block.type == "tool_use" and block.id then
      fresh = fresh and scan.call_ids[block.id] == nil and scan.results[block.id] == nil
      scan.call_ids[block.id] = index
    end
  end
  return fresh
end

-- A message's rendered rows depend on: which of its calls have resolved
-- results (a result can arrive a frame after the call), the EFFECTIVE fold
-- state of each foldable card (collapsing changes the rows), and whether the
-- nav cursor is on one of the message's items (the gutter is baked into the
-- cached rows). All three must be in the cache key or toggling/moving the
-- cursor would render stale rows.
-- Does `cursor_id` name an item that belongs to this message? An item is
-- either the message id itself (a plain text run), a contained tool_use_id,
-- or a `msg.id:block_index` thinking key. Returning the cursor id only when
-- it is local to the message keeps cursor moves from busting every other
-- message's cache entry.
local function message_owns_cursor(msg, cursor_id)
  if cursor_id == nil then
    return false
  end
  if msg.id ~= nil and cursor_id == msg.id then
    return true
  end
  if type(msg.content) == "table" then
    for index, block in ipairs(msg.content) do
      if block.type == "tool_use" and block.id == cursor_id then
        return true
      end
      if block.type == "thinking" or block.type == "compaction" then
        local fold_id = tostring(msg.id or "?") .. ":" .. tostring(index)
        if fold_id == cursor_id then
          return true
        end
      end
    end
  end
  return false
end

-- Content that lays out as text is part of the key: a message that is replaced
-- under the same id, or a theme switch, must not serve rows built for the old
-- one. `sig_theme` is set once per rebuild of the history.
local sig_theme = ""
local presentation_generation = 0
local presentation_signature = ""
-- The chrome the current caches were built under: the raw role, gutter and
-- spacing options plus the hook generation. A change reflows every cached
-- row and the streaming wrap cache.
local chrome_signature = ""

-- The frame's resolved chrome lives in `frame_roles` / `frame_spacing`,
-- declared at the top of the file.
local frame_chrome_cache
local chrome_resolutions = 0

-- Call after changing external state read by a presentation callback. Renderer
-- registration also calls this; rebuilding is deferred to cooperative prepare.
local function invalidate_presentation()
  presentation_generation = presentation_generation + 1
  -- Startup already schedules its first frame; only existing views need waking.
  if presentation_signature ~= "" then rb.ui.request_redraw() end
end

-- `configure` is removed: the role chrome is `rb.opt.ui.transcript.roles`
-- (runtime/ui/options/transcript.json) and the `transcript.role` hook
-- decorates it (runtime/doc/surfaces.md). Kept as a loud error so an old
-- call names what replaced it.
local function configure(_options)
  error("transcript.configure is removed: set rb.opt.ui.transcript.roles", 2)
end

-- Block count plus a hash of the text in them, so a message replaced under
-- the same id with other words is told apart from the one it replaced.
local function message_fingerprint(msg)
  local content_sig
  if type(msg.content) == "table" then
    local parts = { #msg.content }
    for _, block in ipairs(msg.content) do
      local body = block.text or block.thinking or block.output
      if block.type == "tool_result" or block.type == "tool_use" then
        body = encode_value(block)
      end
      if type(body) == "string" then
        parts[#parts + 1] = rb.ui.text.hash(body)
      end
    end
    content_sig = table.concat(parts, ".")
  else
    content_sig = tostring(rb.ui.text.hash(tostring(msg.content or "")))
  end
  return tostring(msg.id) .. ":" .. content_sig
end

local function message_cache_sig(msg, results, folds, cursor_id)
  local cursor_here = message_owns_cursor(msg, cursor_id) and tostring(cursor_id) or ""
  if type(msg.content) ~= "table" then
    return presentation_signature .. "|" .. sig_theme .. "|" .. tostring(rb.ui.text.hash(tostring(msg.content or ""))) .. "|cur=" .. cursor_here
  end
  local parts = { presentation_signature, sig_theme }
  for index, block in ipairs(msg.content) do
    if block.type == "tool_use" and block.id then
      local has_result = results[block.id] and "1" or "0"
      local ft = tool_fold_type(block.name)
      local open = "-"
      if ft then
        open = effective_open(folds, block.id, ft) and "o" or "c"
      end
      parts[#parts + 1] = block.id .. "=" .. has_result .. open
      if grouped_tool(block.name) then
        parts[#parts + 1] = tostring(rb.ui.text.hash(encode_value(block)))
        parts[#parts + 1] = tostring(rb.ui.text.hash(encode_value(results[block.id])))
      end
    elseif block.type == "thinking" and not is_blank(block.text or block.thinking or "") then
      local fold_id = tostring(msg.id or "?") .. ":" .. tostring(index)
      local open = effective_open(folds, fold_id, "thinking") and "o" or "c"
      parts[#parts + 1] = fold_id .. "=" .. open
    elseif block.type == "text" and type(block.text) == "string" then
      parts[#parts + 1] = "t" .. tostring(rb.ui.text.hash(block.text))
    elseif block.type == "compaction" then
      local fold_id = tostring(msg.id or "?") .. ":" .. tostring(index)
      local open = effective_open(folds, fold_id, "compaction") and "o" or "c"
      parts[#parts + 1] = fold_id .. "=" .. open
    end
  end
  parts[#parts + 1] = "cur=" .. cursor_here
  return table.concat(parts, ",")
end

-- Per-message wrapped-rows cache. The dominant cost in this panel used
-- to be re-wrapping every historical message's text on every frame —
-- once a message has been added to the transcript its content never
-- changes, so the wrapped row list for a given (message id, width) is
-- stable. Caching reduces per-frame work from O(total transcript
-- codepoints) to O(message count).
local rows_cache = {}
local cache_width = nil

-- Frame-level cache of the flattened *committed-history* prefix. The per-message
-- cache above still re-splices every message's rows into a fresh global array,
-- rebuilds the item_map, and re-walks correlation on every frame — all O(total
-- history). This caches the finished flattened prefix (pristine content rows +
-- item_map + per-message row ranges + item-id row index) across frames, keyed by
-- a content-only signature that is cheap to compute (no per-message walk).
-- On the hot path — streaming deltas, spinner/cursor-blink timer frames, and
-- nav/cursor/search changes, none of which touch content — the prefix is reused
-- untouched; the only per-frame work is the streaming/queued tail, the viewport
-- slice, and a decoration pass over the visible window. So the frame cost tracks
-- the viewport, not the transcript length.
--
-- Streaming rows and queued-message rows change every frame and are NEVER part of
-- the cached prefix; they are rebuilt and appended fresh below. The cursor bar
-- and search highlight are decoration, applied to the visible window after the
-- slice (see the render body), so they never invalidate this cache either.
local frame_cache = nil
-- Do not expose partial row counts or navigation indexes while building history.
-- A cooperative slice leaves ample room for a single renderer under the watchdog.
local pending_frame = nil
-- The finished frame of the history before an append, kept until the builder
-- can extend it. Every other content change drops it.
local append_base = nil
local HISTORY_SLICE_MS = 20
-- Only the current and most recently used other width own history caches.
local other_width = nil
local content_token = nil
local content_identity = nil
local correlation = nil
local pending_correlation = nil
local correlation_token = nil
local correlation_progress = 0
-- Scalars only: retaining a frame here would keep a third width alive.
local last_view = nil
local resize_anchor = nil
local resize_delta = 0
local last_requested_offset = nil
local published_frame = nil
-- The frame whose item_map Rust holds, and how long that map was. While it is
-- still the frame being extended, an append publishes only the entries after
-- `frame.map_keep` (the shortest prefix kept since the last publish).
local published_map_frame = nil
local published_map_len = 0
local prepared_generation = nil
-- The last complete frame drawn, shown again while correlation scans a
-- transcript that grew at its start (earlier messages paged in), so the
-- screen does not blank to a loading line under a reader who scrolled up.
local last_drawn = nil

-- Turn a finished frame back into a pending build that resumes at message
-- `from`: the rows and items of `from` onward are dropped, those before it
-- are kept as they are. O(what is dropped), not O(history).
local function reopen_frame(frame, from, sig)
  for i = #frame.prefix_rows, frame.msg_spans[from].s + 1, -1 do
    frame.prefix_rows[i] = nil
  end
  frame.map_keep = math.min(frame.map_keep or math.huge, frame.item_marks[from])
  for i = #frame.item_map, frame.item_marks[from] + 1, -1 do
    local id = frame.item_map[i].item_id
    if id ~= nil then frame.item_index[id] = nil end
    frame.item_map[i] = nil
  end
  for i = #frame.msg_spans, from, -1 do
    frame.msg_spans[i], frame.item_marks[i] = nil, nil
  end
  for id, index in pairs(frame.hidden) do
    if index >= from then frame.hidden[id] = nil end
  end
  frame.sig, frame.next_message, frame.count = sig, from, nil
  return frame
end

local function setup(opts)
  group_agent_calls = opts.group_agent_calls == true
  group_background_agents = group_agent_calls or opts.group_background_agents == true
  invalidate_presentation()
end

-- Total content height (in rows) from the previous frame. Used to hold the
-- reading position steady while the transcript grows at the bottom during
-- streaming (issue #72): the difference against the current frame's total is
-- the bottom growth, which is folded back into a scrolled-up offset. Reset to
-- nil on resize (below) so re-wrapping at a new width never counts as growth.
local prev_total_rows = nil

-- Deterministic token for the user's fold overrides. Small (only explicit
-- overrides live here), so this stays O(#overrides), not O(#messages).
local function fold_token(folds)
  local keys = {}
  for key in pairs(folds) do
    keys[#keys + 1] = tostring(key)
  end
  table.sort(keys)
  local parts = {}
  for _, key in ipairs(keys) do
    local value = folds[key]
    local mark = "?"
    if value == true then
      mark = "1"
    elseif value == false then
      mark = "0"
    else
      mark = tostring(value)
    end
    parts[#parts + 1] = key .. "=" .. mark
  end
  -- The thinking default is part of the fold state: a frame that flips it
  -- re-folds every thinking block that has no override.
  parts[#parts + 1] = thinking_default_open and "thinking=open" or "thinking=closed"
  return table.concat(parts, ",")
end

-- Transcript search highlighting ------------------------------------------------
--
-- The first span is the navigation gutter. Offsets in the decoration
-- below are bytes in all remaining spans together, including the indent.
local function row_text(row)
  if not row or row.kind ~= "line" or not row.spans then return "", 0 end
  local parts, indent = {}, 0
  for i = 2, #row.spans do
    local span = row.spans[i]
    local text = span.text or ""
    if span.style == "ui.transcript.thinking.label" then
      -- Only the text after the collapsed label belongs to the trace.
      indent = indent + #table.concat(parts) + #text
      parts = {}
    elseif #parts == 0 and (span.style == "ui.tool.connector"
        or span.style == "ui.transcript.user.prefix" or span.style == "ui.transcript.assistant.prefix") then
      indent = indent + #text
    else
      parts[#parts + 1] = text
    end
  end
  local text = table.concat(parts)
  local first = text:find("%S")
  if not first then return "", 0 end
  return text:sub(first):gsub("%s+$", ""), indent + first - 1
end

local function search_ranges(text, query)
  if text:find("[\128-\255]") or query:find("[\128-\255]") then
    return rb.ui.text.search_ranges(text, query)
  end
  local lower = text:lower()
  local ranges, pos = {}, 1
  while true do
    local first, last = lower:find(query, pos, true)
    if not first then break end
    ranges[#ranges + 1] = { first, last }
    pos = last + 1
  end
  return ranges
end

-- A row break might have eaten whitespace or cut through a single word.
-- Follow the original text to recover exactly those gaps, keeping hard
-- newlines distinct. Only look a little ahead for markup or tool chrome,
-- so a custom renderer that rewrites every line cannot make this quadratic.
local function searchable_rows(rows, span, source)
  local parts, offsets, size, pos = {}, {}, 0, 1
  for i = span.s + 1, span.e do
    local text, indent = row_text(rows[i])
    local gap = "\n"
    if text ~= "" then
      gap = " "
      if type(source) == "string" then
        local sample = source:sub(pos, pos + #text + 128)
        local start, stop = sample:find(text, 1, true)
        if start then
          local skipped = sample:sub(1, start - 1)
          if not skipped:find("%S") then gap = skipped end
          pos = pos + stop
        end
      end
    end
    if size > 0 then
      parts[#parts + 1] = gap
      size = size + #gap
    end
    offsets[i] = { start = size + 1, indent = indent, last = size + #text }
    size = size + #text
    parts[#parts + 1] = text
  end
  return table.concat(parts), offsets
end

-- The row spans belong to one width and layout generation. Cache only
-- matches of the current query, never the flattened text or the rows.
local search_index, indexed_query
local function index_hits(rows, span, query, source)
  local cached = search_index[span]
  if cached then return cached end
  local text, offsets = searchable_rows(rows, span, source)
  local index = { by_row = {}, starts = {} }
  local i = span.s + 1
  for number, hit in ipairs(search_ranges(text, query)) do
    while i <= span.e and offsets[i].last < hit[1] do i = i + 1 end
    local r = i
    while r <= span.e and offsets[r].start <= hit[2] do
      local line = offsets[r]
      local first, last = math.max(hit[1], line.start), math.min(hit[2], line.last)
      if first <= last then
        local ranges = index.by_row[r - 1] or {}
        local shift = line.indent + 1 - line.start
        ranges[#ranges + 1] = { first + shift, last + shift, number }
        index.by_row[r - 1] = ranges
        index.starts[number] = index.starts[number] or r - 1
      end
      r = r + 1
    end
  end
  search_index[span] = index
  return index
end

-- Split visible spans at hit boundaries, retaining styles and links.
-- Only the selected occurrence gets the stronger style, across all rows.
local function highlight_spans(spans, ranges, selected)
  local out, index, base = { spans[1] }, 1, 0
  for i = 2, #spans do
    local span = spans[i]
    local text = span.text or ""
    local pos, last = base + 1, base + #text
    while pos <= last do
      local hit = ranges[index]
      local inside = hit and pos >= hit[1]
      local stop = hit and math.min(last, inside and hit[2] or hit[1] - 1) or last
      local style = inside and (hit[3] == selected and "search.match.active" or "search.match")
      out[#out + 1] = ctx_with(span, {
        text = text:sub(pos - base, stop - base), style = style or span.style,
      })
      if inside and stop == hit[2] then index = index + 1 end
      pos = stop + 1
    end
    base = last
  end
  return out
end

-- Results are painted under an earlier call. Resolve these cards by id
-- even when the result itself has an empty message span.
local function search_span(msg, index, block_no, msg_spans, item_index)
  local span = msg_spans[index]
  local block = msg and type(msg.content) == "table" and msg.content[block_no]
  if not block then return span, msg and msg.content end
  if block.type == "tool_result" then
    local id = block.tool_use_id
    span = item_index[id] or msg_spans[correlation.call_ids[id]] or span
  elseif span and span.blocks then
    span = span.blocks[block_no] or span
  end
  return span, block.text or block.thinking or block.output or block.summary
end

local function prepare(ctx)
    local state = ctx.state or {}
    local transcript = state.transcript or {}
    local messages = transcript.messages or {}
    local streaming = transcript.streaming or {}
    -- The transcript renders borderless: content gets the full panel area
    -- minus a 2-column slack (1 for the baked-in nav gutter, 1 breathing
    -- room at the right edge).
    local area = ctx.area or {}
    local content_width = math.max(1, (tonumber(area.width) or 1) - 2)
    -- Preparation has no allocation yet. Gather at most the available height;
    -- the final closure clips this local preview to the solved viewport.
    local viewport_height = math.max(1, tonumber(ctx.max_height) or tonumber(area.height) or 1)
    local scroll_offset = tonumber(ctx.scroll_offset or 0) or 0

    -- Active search query (committed query wins; falls back to the in-progress
    -- input so highlights update live as the user types in search mode). The
    -- match set and current-match message index come from Rust, recomputed on
    -- every keystroke and every frame while a query is active.
    local search = ctx.search or {}
    local search_query = search.query or search.input
    local search_query_lower = nil
    if type(search_query) == "string" and search_query ~= "" then
      search_query_lower = search_query:lower()
    end
    local search_matches = type(search.matches) == "table" and search.matches or {}
    local active_msg_idx = tonumber(search.current_message)

    local previous_preview = pending_frame and pending_frame.preview
    -- The surface's chrome for this frame: the gutter glyphs resolved before
    -- any row is built or reused, and a signature of the resolved options
    -- plus the hook generation, so an option patch or a hook change reflows
    -- every cached row and the streaming wrap cache. `rb.opt.ui.transcript`
    -- reads back through a proxy (`roles` is a node, not a table), so the
    -- signature encodes what `rb.ui.surface.opt` resolved. A function option
    -- has no one resolution to encode: its identity stands in (a new
    -- assignment is a new closure) and its per-message values are pure in
    -- the vm, which the decoration resolves anyway. Chrome no function
    -- holds is resolved once here, for the whole frame, never per message.
    local function frame_chrome_part(key)
      local ok, raw = pcall(function() return rb.opt.ui.transcript[key] end)
      if not ok then
        return nil, nil
      end
      if type(raw) == "function" then
        return "fn@" .. tostring(raw), nil
      end
      local value = rb.ui.surface.opt("transcript", key, {}) or {}
      return encode_value(value), value
    end
    -- Resolved again only when an option was patched or a hook changed: the
    -- proxy reads and the signature walk are not per-frame work.
    local chrome_key = tostring(rb.ui.surface.opt_generation())
      .. "#" .. tostring(rb.ui.hook.generation())
    local chrome = frame_chrome_cache
    if not chrome or chrome.key ~= chrome_key then
      local roles_sig, roles_value = frame_chrome_part("roles")
      local spacing_sig, spacing_value = frame_chrome_part("spacing")
      local gutter_sig, gutter_value = frame_chrome_part("gutter")
      chrome = {
        key = chrome_key,
        roles = roles_value,
        spacing = spacing_value,
        gutter = gutter_value,
        signature = "roles=" .. tostring(roles_sig)
          .. "\31spacing=" .. tostring(spacing_sig)
          .. "\31gutter=" .. tostring(gutter_sig)
          .. "#hook=" .. tostring(rb.ui.hook.generation()),
      }
      frame_chrome_cache = chrome
      chrome_resolutions = chrome_resolutions + 1
    end
    set_gutter(chrome.gutter or {})
    frame_roles, frame_spacing = chrome.roles, chrome.spacing
    -- The option's default, flipped while <C-o> has flipped the display.
    thinking_default_open = (opt_flag(frame_roles and frame_roles.thinking, "collapsed", true) == false)
      ~= (ctx.thinking_flipped == true)
    local next_chrome_signature = chrome.signature
    local chrome_changed = next_chrome_signature ~= chrome_signature
    if chrome_changed then
      chrome_signature = next_chrome_signature
      stream_cache = {}
    end
    presentation_signature = tostring(presentation_generation)
      .. ":" .. tostring(rb.ui.renderer.generation())
      .. ":" .. next_chrome_signature
    local presentation_changed = prepared_generation ~= presentation_signature
    local resized = cache_width ~= content_width
    if resized or presentation_changed then
      -- last_view belongs to the last complete index, not the preview the
      -- user has since scrolled. Rebase on its logical top before swapping
      -- width caches; a seek with no rows still needs its unapplied delta.
      local origin = previous_preview and previous_preview.visible_top
      if origin and messages[origin.message] then
        resize_anchor = { index = origin.message, id = messages[origin.message].id, row = origin.row - 1 }
        resize_delta = 0
      elseif not previous_preview then
        resize_anchor = last_view
        resize_delta = 0
      end
      if presentation_changed then
        -- Keep correlation and the logical anchor, never old rows or maps.
        -- Dropping references is O(1); the normal sliced builder does the work.
        rows_cache, frame_cache, pending_frame, other_width = {}, nil, nil, nil
        published_frame = nil
        published_map_frame = nil
        prepared_generation = presentation_signature
      end
      local previous = {
        width = cache_width, generation = presentation_signature, rows = rows_cache,
        frame = frame_cache, pending = pending_frame,
      }
      local restored = other_width and other_width.width == content_width
        and other_width.generation == presentation_signature and other_width or nil
      rows_cache = restored and restored.rows or {}
      frame_cache = restored and restored.frame or nil
      pending_frame = restored and restored.pending or nil
      append_base = nil
      other_width = not presentation_changed and previous.width and previous or nil
      cache_width = content_width
      -- Row counts across widths or presentation generations aren't comparable.
      prev_total_rows = nil
    end

    -- Navigation state. The transcript shows the cursor gutter whenever it
    -- is focused for navigation (normal mode or explicit transcript focus).
    -- ctx.folds carries the user's fold overrides; absent ids fall back to
    -- the per-type default.
    local folds = type(ctx.folds) == "table" and ctx.folds or {}
    local cursor_id = ctx.transcript_cursor
    local nav_active = (ctx.mode == "normal") or (ctx.focus == "transcript")
    local search_active = search_query_lower ~= nil

    -- Content vs. decoration split. The cached prefix holds *pristine* content
    -- rows — wrapped text with a permanently-reserved blank gutter column, but
    -- no cursor bar and no search highlight. Those are decoration: they depend
    -- on nav/cursor/search state that changes far more often than content, and
    -- baking them into the cache would make entering nav mode or moving the
    -- cursor invalidate the whole transcript (the measured 85-90ms spikes). So
    -- the signature below covers only what changes content — width, fold state,
    -- and message identity — and the cursor bar + highlight are applied as a
    -- cheap post-pass over just the visible window, far below.
    --
    -- Message identity is proxied by count + the last message's id and content
    -- hash: history is append-only and only the last message grows in place
    -- mid-turn, so a late result or any new message lands as a new tail entry,
    -- bumping the count.
    local last_msg = messages[#messages]
    local last_fingerprint = last_msg and message_fingerprint(last_msg) or "-"
    sig_theme = rb.ui.theme.active() or ""
    local earlier = tonumber(transcript.earlier) or 0
    local token = table.concat({
      "theme=" .. sig_theme,
      "fold=" .. fold_token(folds),
      "session=" .. tostring(state.session_id or transcript.session_id or ""),
      "first=" .. tostring(messages[1] and messages[1].id),
      "n=" .. #messages,
      "last=" .. last_fingerprint,
      "earlier=" .. earlier,
      "starts=" .. (group_background_agents and encode_value(transcript.child_start_notices or {}) or ""),
    }, "\31")
    -- Earlier messages paged in at the start: the messages the view was on
    -- moved down by as many. Keep the view on them. Messages appended in the
    -- same frame come after the old last one, as any append does.
    local prepended = 0
    local held = content_identity and content_identity.count or 0
    if held > 0 and messages[1] and messages[1].id ~= content_identity.first_id
      and tostring(state.session_id or transcript.session_id or "") == content_identity.session then
      for k = 2, #messages - held + 1 do
        if messages[k].id == content_identity.first_id then
          if messages[k + held - 1].id == content_identity.last_id then
            prepended = k - 1
          end
          break
        end
      end
    end
    if prepended > 0 and last_view and last_view.count == content_identity.count then
      last_view.count = last_view.count + prepended
      last_view.index = last_view.index and last_view.index + prepended
      last_view.tail_index = last_view.tail_index and last_view.tail_index + prepended
      last_view.first_id = messages[1].id
      if resize_anchor and resize_anchor ~= last_view and resize_anchor.index then
        resize_anchor.index = resize_anchor.index + prepended
      end
      prev_total_rows = nil
    end
    if last_view and (#messages < last_view.count
      or not messages[last_view.count]
      or messages[last_view.count].id ~= last_view.last_id
      or (messages[1] and messages[1].id) ~= last_view.first_id
      or (last_view.index and (not messages[last_view.index]
        or messages[last_view.index].id ~= last_view.id))
      or (last_view.count == #messages and last_view.fingerprint ~= last_fingerprint)
      or last_view.session ~= tostring(state.session_id or transcript.session_id or "")) then
      last_view, resize_anchor = nil, nil
    end
    if content_token ~= token then
      -- Appends reuse wrapped rows: each message's signature still checks for
      -- newly resolved calls. Replacements must also invalidate old result text.
      local append_only = content_identity and #messages > content_identity.count
        and messages[content_identity.count]
        and messages[content_identity.count].id == content_identity.last_id
        and (messages[1] and messages[1].id) == content_identity.first_id
        and sig_theme == content_identity.theme
        and fold_token(folds) == content_identity.folds
        and tostring(state.session_id or transcript.session_id or "") == content_identity.session
      -- An append extends the last finished frame; a base not consumed yet
      -- (correlation still scanning) stays the one to extend.
      local finished = frame_cache and frame_cache.sig == content_token .. "\31w=" .. content_width
        .. "\31presentation=" .. presentation_signature and frame_cache
      append_base = append_only and (finished or append_base) or nil
      frame_cache, pending_frame = nil, nil
      if append_only then
        if other_width then other_width.frame, other_width.pending = nil, nil end
      elseif prepended > 0 then
        -- No message changed, so their wrapped rows stand; each one's
        -- signature still checks for calls the new messages answer.
        other_width = nil
      else
        rows_cache, other_width = {}, nil
      end
      published_frame = nil
      content_token = token
      content_identity = {
        count = #messages, last_id = last_msg and last_msg.id,
        first_id = messages[1] and messages[1].id, theme = sig_theme,
        folds = fold_token(folds), session = tostring(state.session_id or transcript.session_id or ""),
      }
    end
    -- Correlation is independent of width, theme, folds and presentation. Keep
    -- completed maps across those invalidations, and scan changed history in
    -- bounded slices before any renderer can observe the new maps.
    local correlation_scope = table.concat({ content_identity.session,
      tostring(content_identity.first_id), tostring(group_background_agents),
      tostring(group_agent_calls) }, "\31")
    local correlation_sig = correlation_scope .. "\31" .. #messages .. "\31" .. last_fingerprint
    if correlation_token ~= correlation_sig then
      correlation_token = correlation_sig
      -- Appended messages extend the finished maps when the message the scan
      -- ended on is still there unchanged; anything else rescans from 1.
      local base = correlation
      if base and base.scope == correlation_scope and #messages > base.count
        and messages[base.count] and messages[base.count].id == base.last_id
        and message_fingerprint(messages[base.count]) == base.last_fingerprint then
        base.next_message, base.grouping, base.regroup_from = base.count + 1, false, base.count + 1
        base.extending = true
        correlation, pending_correlation = nil, base
      else
        correlation, pending_correlation = nil, new_correlation()
        correlation_progress = 0
      end
    end
    local slice_deadline = rb.ui.monotonic_ms() + (rb.ui.history_slice_ms or HISTORY_SLICE_MS)
    if pending_correlation then
      local scan = pending_correlation
      repeat
        local msg = messages[scan.next_message]
        if msg then
          local scanned = true
          if scan.grouping then
            for id in pairs(grouped_launch_ids({ msg }, scan.results)) do
              scan.grouped_ids[id] = true
            end
          else
            scanned = correlate_message(scan, msg, scan.next_message) or not scan.extending
          end
          if scanned then
            scan.next_message = scan.next_message + 1
            correlation_progress = correlation_progress + 1
          else
            scan = new_correlation()
            pending_correlation, correlation_progress = scan, 0
          end
        end
        if scan.next_message > #messages then
          if group_background_agents and not scan.grouping and #messages > 0 then
            -- A launch can only change grouping in a message whose call got
            -- its result in this scan, or in a message the scan added.
            scan.grouping, scan.next_message = true, scan.regroup_from
          else
            scan.extending, scan.scope, scan.count = nil, correlation_scope, #messages
            scan.last_id, scan.last_fingerprint = last_msg and last_msg.id, last_fingerprint
            correlation, pending_correlation = scan, nil
            break
          end
        end
      until rb.ui.monotonic_ms() >= slice_deadline
      if pending_correlation then
        rb.ui.request_redraw()
        published_map_frame = nil
        local shown = last_view and last_drawn and last_drawn.width == content_width
          and last_drawn.session == last_view.session and last_drawn.node or nil
        return 65535, function(final_ctx)
          rb.ui.state.set_panel("transcript", {
            loading = true, correlation_progress = correlation_progress,
            loaded_messages = 0, total_messages = #messages, total_rows = 0,
            viewport_height = math.max(1, tonumber(final_ctx.area.height) or 1),
            scroll = {
              offset = scroll_offset, total = 0,
              viewport = math.max(1, tonumber(final_ctx.area.height) or 1),
            },
            leading_rows = 0, trailing_rows = 0, item_map = {},
          })
          return shown or { kind = "text", text = "Loading conversation… correlating tools", style = "body.dim" }
        end
      end
    end
    local agg_sig = token .. "\31w=" .. content_width .. "\31presentation=" .. presentation_signature

    -- Pending indexes cannot clamp the runtime's requested offset. Interpret
    -- changes as row deltas from the logical anchor, not old-width absolutes.
    if resize_anchor and last_requested_offset ~= nil then
      if scroll_offset == 0 then
        resize_delta = 0
      elseif scroll_offset == 65535 then
        resize_anchor = { index = 1, id = messages[1] and messages[1].id, row = -1 }
        resize_delta = 0
      elseif last_requested_offset == 0 and previous_preview then
        local origin = previous_preview.visible_top
        if origin and messages[origin.message] then
          resize_anchor = { index = origin.message, id = messages[origin.message].id, row = origin.row - 1 }
          resize_delta = scroll_offset
        end
      else
        resize_delta = resize_delta + scroll_offset - last_requested_offset
      end
    end

    -- Preview and full-index work go through exactly the same renderer/cache.
    local function message_rows(msg, index)
      if correlation.grouped_ids[(transcript.child_start_notices or {})[msg.id]] then
        pending_frame.hidden[msg.id] = correlation.positions[msg.id]
        return {}, {}
      end
      local sig = message_cache_sig(msg, pending_frame.results, folds, nil)
      local cached = msg.id and rows_cache[msg.id]
      if cached and cached.sig == sig then
        return cached.rows, cached.items
      end
      local rows, items = render_message(msg, index, content_width, ctx,
        pending_frame.results, pending_frame.call_ids, folds)
      rows, items = rows or {}, items or {}
      apply_gutter(rows, 1, #rows, false)
      if msg.id then
        rows_cache[msg.id] = { sig = sig, rows = rows, items = items }
      end
      return rows, items
    end

    -- Committed-history prefix: pristine flattened content rows, the absolute
    -- item_map, per-message row ranges (for search highlighting), and an
    -- item_id -> row-range index (for the cursor bar). All four are content-
    -- derived, so they are reused verbatim across nav/cursor/search changes and
    -- rebuilt only when the content signature misses.
    local prefix_rows, item_map, msg_spans, item_index
    local prefix_from_cache = false
    local preview = false
    if frame_cache ~= nil and frame_cache.sig == agg_sig then
      prefix_rows = frame_cache.prefix_rows
      item_map = frame_cache.item_map
      msg_spans = frame_cache.msg_spans
      item_index = frame_cache.item_index
      prefix_from_cache = published_frame == agg_sig
    else
      frame_cache = nil
      if pending_frame == nil or pending_frame.sig ~= agg_sig then
        local base, changed_from = append_base, correlation.changed_from
        append_base, correlation.changed_from = nil, math.huge
        if base and base.results == correlation.results then
          -- After an append, lay out again from the first message whose rows
          -- can differ: the last one the frame had (it may have grown), one
          -- whose call got its result, or a start notice that hid or showed.
          local from = math.min(base.count, changed_from)
          if group_background_agents then
            local notices = transcript.child_start_notices or {}
            for id, index in pairs(base.hidden) do
              if not correlation.grouped_ids[notices[id]] then from = math.min(from, index) end
            end
            for id, spawn in pairs(notices) do
              local index = correlation.positions[id]
              if index and correlation.grouped_ids[spawn] and not base.hidden[id] then
                from = math.min(from, index)
              end
            end
          end
          pending_frame = reopen_frame(base, from, agg_sig)
        else
          pending_frame = {
            sig = agg_sig, next_message = 1,
            prefix_rows = {}, item_map = {}, msg_spans = {}, item_index = {},
            item_marks = {}, hidden = {},
            results = correlation.results, call_ids = correlation.call_ids,
          }
          if #messages > 0 then
            pending_frame.prefix_rows[1] = spacer(1)
          end
          if earlier > 0 then
            -- What the daemon did not send: the panel asks for it when the
            -- reader reaches this row.
            pending_frame.prefix_rows[#pending_frame.prefix_rows + 1] = line_node(
              string.format("  ↑ %d earlier %s", earlier, earlier == 1 and "message" or "messages"),
              "body.dim")
            pending_frame.prefix_rows[#pending_frame.prefix_rows + 1] = spacer(1)
          end
        end
      end
      local building = pending_frame
      prefix_rows = building.prefix_rows
      item_map = building.item_map
      msg_spans = building.msg_spans
      item_index = building.item_index
      -- Reflow the visible messages before spending the remaining slice on
      -- the global index. Walking invisible/empty records is sliced as well.
      if last_view then
        resize_anchor = resize_anchor or last_view
        local anchor = resize_anchor
        local p = building.preview
        local bottom = scroll_offset == 0
        if not p or p.height ~= viewport_height or p.bottom ~= bottom
          or (not bottom and (p.anchor_id ~= anchor.id or p.anchor_offset ~= anchor.row
            or p.requested_delta ~= resize_delta)) then
          p = { rows = {}, origins = {}, items = {}, height = viewport_height, bottom = bottom,
            anchor_id = anchor.id, anchor_offset = anchor.row, delta = resize_delta,
            requested_delta = resize_delta,
            next_message = bottom and (anchor.count == #messages and anchor.tail_index or #messages)
              or (anchor.index or #messages),
            skip = bottom and 0 or (anchor.row or 0), seek = not bottom, done = false }
          building.preview = p
        end
        repeat
          if p.done then break end
          local i = p.next_message
          if i < 1 or i > #messages then p.done = true; break end
          local rows, items = message_rows(messages[i], i)
          if p.seek then
            if p.delta ~= nil then
              p.skip = math.min(p.skip, math.max(0, #rows - 1)) - p.delta
              p.delta = nil
            end
            -- Traverse at message granularity, including empty records, under
            -- the same slice deadline. Completion uses the exact index below.
            if p.skip < 0 and i > 1 then
              p.next_message = i - 1
              local previous = message_rows(messages[i - 1], i - 1)
              p.skip = p.skip + #previous
            elseif p.skip >= #rows and i < #messages then
              p.skip = p.skip - #rows
              p.next_message = i + 1
            else
              p.seek = false
              p.skip = math.max(-1, p.skip)
            end
          end
          if not p.seek then
          p.items[i] = items
          if bottom then
            -- Keep only a viewport of row references, not another full index.
            local kept, origins = {}, {}
            local needed = viewport_height - #p.rows
            for r = math.max(1, #rows - needed + 1), #rows do
              kept[#kept + 1] = rows[r]
              origins[#origins + 1] = { message = i, row = r }
            end
            for j, row in ipairs(p.rows) do
              kept[#kept + 1] = row
              origins[#origins + 1] = p.origins[j]
            end
            p.rows, p.origins = kept, origins
            p.next_message = i - 1
          else
            local skip = math.min(p.skip, math.max(0, #rows - 1))
            if skip < 0 then
              p.rows[#p.rows + 1] = spacer(1)
              p.origins[#p.origins + 1] = { message = i, row = 0 }
              skip = 0
            end
            for r = skip + 1, math.min(#rows, skip + viewport_height - #p.rows) do
              p.rows[#p.rows + 1] = rows[r]
              p.origins[#p.origins + 1] = { message = i, row = r }
            end
            p.skip = 0
            p.next_message = i + 1
          end
          p.done = #p.rows >= viewport_height
          end
        until rb.ui.monotonic_ms() >= slice_deadline
      end
      for msg_index_1 = building.next_message, #messages do
        -- Always advance the index at least once, even if the preview used
        -- this slice. Otherwise foreground updates can starve completion.
        local msg = messages[msg_index_1]
        local msg_rows, items = message_rows(msg, msg_index_1)

        -- Splice this message's rows into the prefix list and translate item
        -- offsets to absolute 0-based ranges for the item_map and item_index.
        local base = #prefix_rows
        for i = 1, #msg_rows do
          prefix_rows[#prefix_rows + 1] = msg_rows[i]
        end
        -- Absolute 0-based row range for the whole message (used to locate
        -- search-matched rows in the visible window).
        local span = { s = base, e = #prefix_rows }
        if msg_rows.blocks then
          span.blocks = {}
          for i, block in pairs(msg_rows.blocks) do
            span.blocks[i] = { s = base + block.s, e = base + block.e }
          end
        end
        msg_spans[msg_index_1] = span
        building.item_marks[msg_index_1] = #item_map
        for _, item in ipairs(items) do
          local start_row = base + item.first - 1
          local end_row = base + item.last
          item_map[#item_map + 1] = {
            item_id = item.item_id,
            foldable = item.foldable == true,
            fold_id = item.fold_id,
            fold_type = item.fold_type,
            open = item.open,
            start_row = start_row,
            end_row = end_row,
          }
          if item.item_id ~= nil then
            item_index[item.item_id] = { s = start_row, e = end_row }
          end
        end
        building.next_message = msg_index_1 + 1
        if rb.ui.monotonic_ms() >= slice_deadline then break end
      end
      if building.next_message <= #messages then
        if building.preview then
          preview = true
          prefix_rows = building.preview.rows
          item_map, msg_spans, item_index = {}, {}, {}
          -- Decoration uses viewport-local coordinates, never a provisional
          -- global navigation map. Retain the original search message indices.
          local p = building.preview
          local first = 1
          while first <= #p.origins do
            local origin = p.origins[first]
            local last = first
            while last < #p.origins and p.origins[last + 1].message == origin.message do
              last = last + 1
            end
            msg_spans[origin.message] = { s = first - 1, e = last }
            local base = first - origin.row
            for _, item in ipairs(p.items[origin.message]) do
              local s = math.max(first - 1, base + item.first - 1)
              local e = math.min(last, base + item.last)
              if item.item_id ~= nil and s < e then
                item_index[item.item_id] = { s = s, e = e }
              end
            end
            first = last + 1
          end
          rb.ui.request_redraw()
        else
          rb.ui.request_redraw()
          published_map_frame = nil
          return 65535, function(final_ctx)
            rb.ui.state.set_panel("transcript", {
              loading = true,
              correlation_progress = correlation_progress,
              loaded_messages = building.next_message - 1,
              total_messages = #messages,
              total_rows = 0,
              viewport_height = math.max(1, tonumber(final_ctx.area.height) or 1),
              scroll = {
                offset = scroll_offset, total = 0,
                viewport = math.max(1, tonumber(final_ctx.area.height) or 1),
              },
              leading_rows = 0,
              trailing_rows = 0,
              item_map = {},
            })
            return {
              kind = "text",
              text = string.format("Loading conversation… %d/%d messages", building.next_message - 1, #messages),
              style = "body.dim",
            }
          end
        end
      end

      if not preview then
        building.count, building.preview = #messages, nil
        pending_frame, frame_cache = nil, building
      end
    end

    -- Fresh per-frame tail: streaming rows and queued-message rows change every
    -- frame and are kept out of the cached prefix. `prefix_rows` is treated as
    -- read-only here so the cache stays intact between frames.
    local tail_rows = {}
    append_streaming_rows(tail_rows, streaming, content_width, ctx)
    append_live_rows(tail_rows, content_width, ctx, "tail")
    -- The lead blocks go under the last message and above the reply that
    -- streams; in a session with nothing yet, above the welcome screen.
    local lead_rows = {}
    append_live_rows(lead_rows, content_width, ctx, "lead")

    -- Build the cards of what waits (messages the daemon holds for a turn,
    -- commands this terminal holds) and pin them to the bottom of the
    -- panel.  When the transcript content is shorter than the viewport,
    -- blank rows are inserted between the content and the queue cards so
    -- they land at the absolute bottom rather than floating mid-panel.
    local queued = transcript.queued_messages or {}
    local queued_rows = {}
    for _, qmsg in ipairs(queued) do
      -- A command waits for the turn like a message does, but it does not
      -- go to the model: say so, and when it runs.
      local label = "\226\143\179 queued"
      if qmsg.command then
        label = "\226\143\179 queued command, runs when the turn ends"
      elseif qmsg.delivery == "steer" then
        label = "\226\143\179 steering, joins the turn at its next step"
      elseif qmsg.delivery == "queue" then
        label = "\226\143\179 queued, sent when the turn ends"
      elseif qmsg.delivery == "interrupt" then
        label = "\226\143\179 interrupting, sent as soon as the turn stops"
      end
      if #queued > 1 then
        label = label .. " (" .. tostring(qmsg.index + 1) .. "/" .. tostring(#queued) .. ")"
      end
      queued_rows[#queued_rows + 1] = { kind = "spacer", height = 1 }
      queued_rows[#queued_rows + 1] = {
        kind = "line",
        spans = {
          { text = " " .. label, style = "ui.transcript.queued" },
        },
      }
      -- qmsg.text is the head of the queued message; hidden_lines counts
      -- what it leaves out. A queued paste would otherwise fill the panel
      -- and be laid out again on every frame.
      for seg in qmsg.text:gmatch("[^\n]+") do
        queued_rows[#queued_rows + 1] = {
          kind = "line",
          spans = {
            { text = "   ", style = "ui.transcript.queued" },
            { text = expand_tabs(seg), style = "ui.transcript.queued" },
          },
        }
      end
      local hidden = tonumber(qmsg.hidden_lines) or 0
      if hidden > 0 then
        queued_rows[#queued_rows + 1] = {
          kind = "line",
          spans = {
            { text = "   ", style = "ui.transcript.queued" },
            { text = string.format("… %d more %s", hidden, hidden == 1 and "line" or "lines"),
              style = "ui.transcript.queued" },
          },
        }
      end
    end

    local intrinsic_rows = #prefix_rows + #tail_rows + #queued_rows
    if #queued_rows > 0 then intrinsic_rows = intrinsic_rows + 1 end
    if #(streaming.live_output or {}) > 0 and #tail_rows > 0 and #prefix_rows > 0
      and #lead_rows == 0 and prefix_rows[#prefix_rows].kind == "spacer" then
      intrinsic_rows = intrinsic_rows - 1
    end
    local welcome_node
    if intrinsic_rows == 0 then
      -- Preparation has no allocated height. Build the natural welcome once,
      -- then clip that same node to the final area instead of measuring zero.
      local welcome_ctx = ctx_with(ctx, { area = { width = area.width,
        height = (tonumber(area.height) or 0) > 0 and area.height or 65535 } })
      welcome_node = rb.ui.welcome.render(welcome_ctx)
      -- A lead block goes first: the welcome below it may be cut at the
      -- bottom of a short screen, the notice may not.
      if #lead_rows > 0 then
        -- The welcome opens with a blank row of its own, which ends the
        -- block in place of its spacer; one blank row heads the screen.
        local children = { spacer(1) }
        local last = #lead_rows
        if lead_rows[last].kind == "spacer" then last = last - 1 end
        for at = 1, last do
          children[#children + 1] = lead_rows[at]
        end
        children[#children + 1] = welcome_node
        welcome_node = { kind = "vstack", children = children }
      end
      intrinsic_rows = rb.ui.renderer.height(welcome_node, area.width or 1)
    elseif #lead_rows > 0 then
      for at = #lead_rows, 1, -1 do
        table.insert(tail_rows, 1, lead_rows[at])
      end
      intrinsic_rows = intrinsic_rows + #lead_rows
    end

    -- A partial local preview is not an intrinsic global content measurement.
    -- Keep the available viewport until the complete map can size it exactly.
    if preview then intrinsic_rows = 65535 end
    return intrinsic_rows, function(final_ctx)
    viewport_height = math.max(1, tonumber(final_ctx.area.height) or 1)
    if #queued_rows > 0 then
      local gap = viewport_height - #prefix_rows - #tail_rows - #queued_rows - 1
      if gap > 0 then
        for _ = 1, gap do tail_rows[#tail_rows + 1] = spacer(1) end
      end
      for _, qr in ipairs(queued_rows) do
        tail_rows[#tail_rows + 1] = qr
      end
      -- Like any message, the queue does not sit against the status line.
      tail_rows[#tail_rows + 1] = spacer(1)
    end

    local prefix_len = #prefix_rows
    -- A live tool tail reads as part of the call above it: take back the blank
    -- row that ends the committed message, so no gap separates them.
    if #(streaming.live_output or {}) > 0 and #tail_rows > 0 and prefix_len > 0
      and #lead_rows == 0 then
      local last_prefix = prefix_rows[prefix_len]
      if type(last_prefix) == "table" and last_prefix.kind == "spacer" then
        prefix_len = prefix_len - 1
      end
    end
    local total_rows = prefix_len + #tail_rows

    if total_rows == 0 and not preview then
      prev_total_rows = 0
      published_map_frame = nil
      if rb.ui.state and rb.ui.state.set_panel then
        rb.ui.state.set_panel("transcript", {
          -- Nothing scrolls while the welcome screen shows: `total_rows`
          -- still names its height for the keys that read it.
          scroll = { offset = 0, total = 0, viewport = viewport_height },
          leading_rows = 0,
          trailing_rows = 0,
          item_map = {},
          viewport_height = viewport_height,
          total_rows = intrinsic_rows,
        })
      end
      return welcome_node
    end

    -- Hold the reading position steady while the transcript grows at the bottom
    -- during streaming (issue #72). The viewport is bottom-anchored, so appended
    -- rows would otherwise slide the visible window down and push what the user
    -- is reading up off-screen. When scrolled up (scroll_offset > 0) the bottom
    -- growth since the previous frame is folded back into the offset; at offset
    -- 0 the viewport stays pinned to the live tail. prev_total_rows resets on
    -- resize, so re-wrapping is never mistaken for growth.
    local requested_offset = scroll_offset
    if preview then
      -- These are viewport-local rows, never global navigation coordinates.
      scroll_offset = pending_frame.preview.bottom and 0 or math.max(0, total_rows - viewport_height)
      prev_total_rows = nil
    elseif resize_anchor and scroll_offset > 0 then
      local span = resize_anchor.index and msg_spans[resize_anchor.index]
      if span then
        local top = span.s + math.min(resize_anchor.row or 0, math.max(0, span.e - span.s - 1))
        scroll_offset = math.max(0, total_rows - viewport_height - top + resize_delta)
      end
      prev_total_rows = nil
    elseif prev_total_rows ~= nil and scroll_offset > 0 then
      scroll_offset = rb.ui.viewport.compensate_growth(scroll_offset, prev_total_rows, total_rows)
    end
    if not preview then
      prev_total_rows = total_rows
      resize_anchor = nil
    end

    -- A fresh search target wins over growth and resize compensation. Once
    -- Rust consumes this frame's scroll report, manual scrolling stays put.
    -- A preview has local coordinates only, so wait for the completed map.
    if indexed_query ~= search_query_lower then
      indexed_query = search_query_lower
      search_index = setmetatable({}, { __mode = "k" })
    end
    local active_span, active_hits
    local selected = search.block_occurrence or search.occurrence or 1
    if search_active and active_msg_idx then
      local msg = messages[active_msg_idx + 1]
      local source
      active_span, source = search_span(msg, active_msg_idx + 1, search.block or 1, msg_spans, item_index)
      if active_span and active_span.s < active_span.e then
        active_hits = index_hits(prefix_rows, active_span, search_query_lower, source)
      end
    end
    if not preview then
      local restore = search.restore
      local top
      if type(restore) == "table" then
        local span = msg_spans[correlation.positions[restore.id]]
        if span then
          top = span.s + math.min(restore.row or 0, math.max(0, span.e - span.s - 1))
        end
      elseif search.seek and active_hits then
        local hit = active_hits.starts[selected] or active_span.s
        top = hit - math.floor(viewport_height / 2)
      end
      if top then scroll_offset = math.max(0, total_rows - viewport_height - math.max(0, top)) end
    end
    local window = rb.ui.viewport.fixed_height(total_rows, 1, viewport_height, scroll_offset)
    local children = {}

    local vis_first = window.first_visible or 0
    local vis_last = window.last_visible or -1
    if preview then
      -- The fresh tail can clip committed preview rows at the top. Anchor
      -- subsequent scrolling/resizing to what was displayed, not gathered.
      pending_frame.preview.visible_top = vis_first < prefix_len
        and pending_frame.preview.origins[vis_first + 1] or nil
    end

    -- Decoration inputs, resolved once for the visible window only.
    --
    -- Cursor bar: the focused item's absolute [start, end) row range, looked up
    -- from the cached item_index in O(1). Only present in nav mode.
    local cursor_s, cursor_e
    if nav_active and cursor_id ~= nil and item_index then
      local range = item_index[cursor_id]
      if range then
        cursor_s, cursor_e = range.s, range.e
      end
    end

    -- A passive match needs no index until the message is visible.
    -- Several occurrences in the same block share one projection.
    local hl_by_row
    if search_active then
      hl_by_row = {}
      local function mark(span, source)
        if not span or span.e <= vis_first or span.s > vis_last or span.s >= span.e then return end
        local index = index_hits(prefix_rows, span, search_query_lower, source)
        for r = math.max(span.s, vis_first), math.min(span.e - 1, vis_last) do
          local ranges = index.by_row[r]
          if ranges then
            hl_by_row[r] = { ranges = ranges, selected = index == active_hits and selected or nil }
          end
        end
      end
      for _, matched in ipairs(search_matches) do
        local i = matched + 1
        local span = msg_spans[i]
        if span and span.e > vis_first and span.s <= vis_last and span.s < span.e then
          local msg = messages[i]
          if msg and type(msg.content) == "table" then
            for n, block in ipairs(msg.content) do
              if block.type ~= "thinking" or search.include_collapsed
                or effective_open(folds, tostring(msg.id) .. ":" .. n, "thinking") then
                mark(search_span(msg, i, n, msg_spans, item_index))
              end
            end
          else
            mark(span, msg and msg.content)
          end
        end
      end
      -- A result can have no rows of its own and use an earlier call's card.
      if active_hits then mark(active_span) end
    end

    -- Copy only the visible window. Rows resolve out of the cached prefix or the
    -- fresh tail by absolute index, so the prefix is never re-flattened — the
    -- per-frame copy is bounded by the viewport, not the transcript length.
    -- Decoration (cursor bar, search highlight) is applied copy-on-write so the
    -- cached pristine rows are never mutated.
    local clock_runs = false
    for idx = vis_first + 1, vis_last + 1 do
      local row
      if idx <= prefix_len then
        row = prefix_rows[idx]
        if type(row) == "table" and row.kind == "line" and type(row.spans) == "table" then
          -- A job card's clock reads the jobs of this frame, so the cached
          -- row holds a blank for it (`rb.ui.job_clock`).
          local running
          row, running = job_clock.decorate(row, state)
          clock_runs = clock_runs or running
          local zero = idx - 1
          local is_cursor_row = cursor_s ~= nil and zero >= cursor_s and zero < cursor_e
          local hl_style = hl_by_row and hl_by_row[zero] or nil
          if is_cursor_row or hl_style then
            local spans = {}
            for i = 1, #row.spans do
              spans[i] = row.spans[i]
            end
            local row_style = row.style
            if is_cursor_row then
              -- Overwrite the reserved blank gutter (always span 1) with the
              -- cursor bar and raise the whole line's background.
              spans[1] = { text = CURSOR_GUTTER, style = "ui.transcript.gutter.cursor" }
              row_style = "ui.transcript.cursor.line"
            end
            if hl_style then
              spans = highlight_spans(spans, hl_style.ranges, hl_style.selected)
            end
            row = { kind = "line", style = row_style, spans = spans }
          end
        end
      else
        row = tail_rows[idx - prefix_len]
      end
      if row ~= nil then
        children[#children + 1] = row
      end
    end

    -- A running job's clock moves on, so the card on screen needs a frame in a second.
    if clock_runs then rb.ui.request_redraw_after(1000) end

    if not preview then
      -- Find the logical top message without retaining this width's frame.
      local lo, hi = 1, #messages
      while lo <= hi do
        local mid = math.floor((lo + hi) / 2)
        if msg_spans[mid].e <= vis_first then lo = mid + 1 else hi = mid - 1 end
      end
      local index = math.min(lo, #messages)
      local span = msg_spans[index]
      lo, hi = 1, #messages
      while lo <= hi do
        local mid = math.floor((lo + hi) / 2)
        if msg_spans[mid].e < #prefix_rows then lo = mid + 1 else hi = mid - 1 end
      end
      last_view = #messages > 0 and {
        tail_index = math.min(lo, #messages),
        index = index, id = messages[index].id,
        row = span and math.max(-1, vis_first - span.s) or 0,
        count = #messages, first_id = messages[1].id,
        last_id = last_msg.id, fingerprint = last_fingerprint,
        session = tostring(state.session_id or transcript.session_id or ""),
      } or nil
    end
    if rb.ui.state and rb.ui.state.set_panel then
      -- The item_map is O(#items) to serialize across the Lua/Rust boundary. It
      -- only changes when the committed prefix is rebuilt, so on a cache hit
      -- omit it and flag it unchanged — the runtime carries the last published
      -- map forward. This keeps the per-frame publish cost bounded by the small
      -- viewport payload instead of the whole transcript's navigable items.
      -- After an append to the frame Rust already holds, only the entries past
      -- the kept prefix are sent and Rust stitches them on (see item_map.rs).
      local map_full, map_tail, map_keep = nil, nil, nil
      if not prefix_from_cache then
        local frame = (not preview) and frame_cache or nil
        if frame and published_map_frame == frame
            and frame.map_keep and frame.map_keep <= published_map_len then
          map_keep = frame.map_keep
          map_tail = table.move(item_map, map_keep + 1, #item_map, 1, {})
        else
          map_full = item_map
        end
        if frame then
          frame.map_keep = nil
          published_map_frame, published_map_len = frame, #item_map
        else
          published_map_frame = nil
        end
      end
      local panel_state = {
        -- The scroll report drives the runtime's scrollbar and the scroll
        -- share it patches into `state.transcript.scroll_pct`.
        scroll = {
          offset = preview and requested_offset or window.clamped_offset,
          total = not preview and total_rows or 0,
          viewport = viewport_height,
        },
        top_id = not preview and last_view and last_view.id or nil,
        top_row = not preview and last_view and last_view.row or nil,
        leading_rows = not preview and window.leading_rows or 0,
        trailing_rows = not preview and window.trailing_rows or 0,
        item_map = map_full,
        item_map_keep = map_keep,
        item_map_tail = map_tail,
        item_map_len = map_tail and #item_map or nil,
        item_map_unchanged = prefix_from_cache,
        loading = preview,
        preview = preview,
        correlation_progress = correlation_progress,
        loaded_messages = preview and (pending_frame.next_message - 1) or nil,
        total_messages = #messages,
        viewport_height = viewport_height,
        total_rows = not preview and total_rows or 0,
      }
      -- Rust refuses a tail when it holds no list to extend (the panel state
      -- was cleared, or the panel left the layout). Send the whole list then.
      if rb.ui.state.set_panel("transcript", panel_state) == false then
        panel_state.item_map = item_map
        panel_state.item_map_keep, panel_state.item_map_tail, panel_state.item_map_len = nil, nil, nil
        rb.ui.state.set_panel("transcript", panel_state)
      end
    end
    last_requested_offset = preview and requested_offset or window.clamped_offset
    published_frame = not preview and agg_sig or nil
    local node = {
      kind = "vstack",
      children = children,
    }
    if not preview then
      last_drawn = {
        node = node, width = content_width,
        session = tostring(state.session_id or transcript.session_id or ""),
      }
      -- The top of what the transcript holds is on screen (the first
      -- message starts in the window, as when nav mode reaches it) and more
      -- comes before it: ask for it.
      local first_span = msg_spans and msg_spans[1]
      if earlier > 0 and first_span and vis_first <= first_span.s
        and rb.ui.transcript and rb.ui.transcript.load_earlier then
        rb.ui.transcript.load_earlier()
      end
    end
    return node
    end
end

rb.ui.panel.register("transcript", {
  description = "Main conversation transcript",
  prepare = prepare,
  render = function(ctx)
    local _, render = prepare(ctx)
    return render(ctx)
  end,
})

return {
  setup = setup,
  configure = configure,
  invalidate_presentation = invalidate_presentation,
  -- How many times the chrome options were resolved: once per change.
  chrome_resolutions = function() return chrome_resolutions end,
}
