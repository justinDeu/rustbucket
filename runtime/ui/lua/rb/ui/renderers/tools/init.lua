-- The tool surface (runtime/doc/surfaces.md, "tool"): the cards a tool call
-- and its result draw in the transcript, decomposed into four hooks —
-- `tool.call` (the whole card, call and result together), `tool.header` (the
-- header's spans), `tool.summary` (the one-line input summary, a string) and
-- `tool.result` (the rows under the connector). Every hook is keyed by tool
-- name, `*` covered, and gets one plain vm whose `id` and `_rev` stand for
-- it in the wrapper's cache. The per-tool built-ins live in the family
-- modules beside this one; `diff.lua` draws the diffs.

local M = {}
local structured = require("rb.ui.renderers.tools.structured")

rb.ui.surface.define("tool", {
  version = 1,
  groups = {
    "glyph", "label", "summary", "connector", "output", "hint", "notice",
    "auto", "prompt", "cmd", "job",
  },
  hooks = {
    call = "row", -- the whole card: the call and, once there is one, its result
    header = "row", -- the header's spans
    summary = "row", -- the input summary, a string
    result = "row", -- the rows under the connector of a result
  },
})

-- Tools whose card folds the result in: one card for the call and what it
-- answered, drawn by the family modules. Every other tool draws the call and
-- the result as two cards.
local COMPACT_TOOLS = { shell = true, read_file = true, grep = true, glob = true }

-- The most result rows an open card shows; the middle is elided with a count.
local MAX_RESULT_LINES = 20
-- Per-line display cap while collapsed, so one enormous logical line (a
-- minified-JSON response) cannot wrap to its full height in both fold states.
local COLLAPSED_LINE_CHARS = 160

-- A cancelled call's result text starts with this (rb-agent's executor).
local INTERRUPTED_PREFIX = "Tool call interrupted:"

-- ---------------------------------------------------------------------------
-- Shared helpers
-- ---------------------------------------------------------------------------

function M.encode_value(value)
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
        parts[#parts + 1] = M.encode_value(value[index])
      end
      return "[" .. table.concat(parts, ", ") .. "]"
    end

    local keys = {}
    for key, _ in pairs(value) do
      keys[#keys + 1] = tostring(key)
    end
    table.sort(keys)
    for _, key in ipairs(keys) do
      parts[#parts + 1] = string.format("%s: %s", key, M.encode_value(value[key]))
    end
    return "{ " .. table.concat(parts, ", ") .. " }"
  elseif value_type == "string" then
    return string.format("%q", value)
  elseif value == nil then
    return "null"
  end
  return tostring(value)
end

-- Truncate to `max` display codepoints, appending an ellipsis when cut.
function M.truncate_chars(s, max)
  s = tostring(s)
  local count = utf8.len(s)
  if not count or count <= max then
    return s
  end
  local out = {}
  local i = 0
  for _, cp in utf8.codes(s) do
    i = i + 1
    if i > max then
      break
    end
    out[#out + 1] = utf8.char(cp)
  end
  return table.concat(out) .. "…"
end

function M.split_lines(text)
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

-- Drop trailing blank lines so a card stays tight.
function M.trim_lines(lines)
  while #lines > 0 and tostring(lines[#lines]):match("^%s*$") do
    lines[#lines] = nil
  end
  return lines
end

-- A tool call's `path`-like argument, whatever the tool named the field.
function M.input_path(input)
  if type(input) ~= "table" then
    return nil
  end
  local path = input.path or input.file_path or input.file
  if type(path) == "string" and path ~= "" then
    return path
  end
  return nil
end

-- A file's path the way the call named it. A tool resolves the path it was
-- given ("sample.txt") to an absolute one, and a diff header under the card
-- title would repeat it in full: one long line that wraps on a narrow
-- terminal. A path that is not the call's own stays as it is.
function M.as_called(path, input)
  local called = M.input_path(input)
  if not called or called:sub(1, 1) == "/" then
    return path
  end
  called = called:gsub("^%./", "")
  if path ~= called and path:sub(-(#called + 1)) == "/" .. called then
    return called
  end
  return path
end

-- A result's text, whatever shape its output came in.
function M.output_text(result)
  local output = result and (result.output or result.content) or nil
  if type(output) == "table" then
    local parts = {}
    for _, item in ipairs(output) do
      if item.type == "text" then
        parts[#parts + 1] = tostring(item.text or "")
      end
    end
    return table.concat(parts, "\n")
  end
  return type(output) == "string" and output or ""
end

-- ---------------------------------------------------------------------------
-- Options
-- ---------------------------------------------------------------------------

-- The per-tool overrides of `rb.opt.ui.tool.tools`, read through the option
-- machinery. One call per render.
local function tool_options()
  local tools = rb.ui.surface.opt("tool", "tools", {})
  if type(tools) ~= "table" then
    return nil
  end
  return tools
end

local function per_tool(tools, name)
  local per = tools and tools[name] or nil
  if type(per) ~= "table" then
    return nil
  end
  return per
end

-- The collapsed-line budget of one tool: its own override, then the
-- surface's.
local function collapsed_lines(opts, tool)
  local per = per_tool(opts.tools, tool)
  local own = per and tonumber(per.collapsed_lines) or nil
  return math.max(1, own or tonumber(opts.collapsed_lines) or 5)
end

-- The width a card draws at: the ctx's own when it carries one, else the
-- 80-column fallback the built-ins assume. A ctx without a width (a renderer
-- called directly, a test host with no screen) never draws at column zero.
local function card_width(ctx)
  local width = type(ctx) == "table" and tonumber(ctx.width) or nil
  if width == nil or width < 8 then
    return 80
  end
  return math.floor(width)
end

-- The expand hint with a count before it. A leading … belongs to the bare
-- hint, so it is dropped when a count stands there instead.
local function expand_hint(opts, count)
  local text = (opts.text and opts.text.expand) or "… za to expand"
  local bare = text:gsub("^%s*…%s*", "")
  if count then
    return string.format("%d more lines · %s", count, bare)
  end
  return bare
end

local function collapse_hint(opts, count)
  local text = (opts.text and opts.text.collapse) or "za to collapse"
  if count then
    return string.format("%d lines · %s", count, text)
  end
  return text
end

local function no_output_text(opts, is_error)
  local text = (opts.text and opts.text.no_output) or "(no output)"
  return is_error and ("error " .. text) or text
end

-- The compact card's fold hints: the whole result is folded away, so the
-- words say what toggling does rather than counting lines.
local function details_hint(opts, expand)
  if expand then
    return "Show details · " .. expand_hint(opts)
  end
  return "Hide details · " .. collapse_hint(opts)
end

M.hints = {
  expand = expand_hint,
  collapse = collapse_hint,
  no_output = no_output_text,
  details = details_hint,
}

-- ---------------------------------------------------------------------------
-- The vm
-- ---------------------------------------------------------------------------

-- The `_rev` share of one string: a hash of its head and its tail, so a
-- large result cannot make the revision slow and a change anywhere but the
-- very middle of a long text still moves it.
local function hpart(s)
  s = tostring(s or "")
  local tail = #s > 8192 and tostring(rb.ui.text.hash(s:sub(-8192), 8192)) or ""
  return tostring(rb.ui.text.hash(s, 8192)) .. "/" .. tail .. "/" .. tostring(#s)
end

local function json_of(value)
  if value == nil then
    return ""
  end
  local ok, encoded = pcall(rb.json.encode, value)
  return ok and encoded or ""
end

local function decode_input(input)
  if type(input) == "table" then
    return input
  end
  if type(input) == "string" then
    local ok, decoded = pcall(rb.json.decode, input)
    if ok and type(decoded) == "table" then
      return decoded
    end
  end
  return nil
end

local function call_status(input, result)
  if type(result) == "table" then
    if result.is_error == true then
      if M.output_text(result):find("^" .. INTERRUPTED_PREFIX) then
        return "cancelled"
      end
      return "err"
    end
    return "ok"
  end
  if type(input) == "string" then
    return "streaming"
  end
  return "pending"
end

-- The status a glyph answers to. A cancelled call draws with the error
-- glyph: it did not answer well.
local function glyph_status(status)
  return status == "cancelled" and "err" or status
end

function M.glyph_style(status)
  return "ui.tool.glyph." .. glyph_status(status)
end

function M.glyph_text(vm, opts)
  opts = opts or {}
  local per = per_tool(opts.tools, vm.tool)
  if per and type(per.glyph) == "string" and per.glyph ~= "" then
    return per.glyph
  end
  local glyphs = opts.glyphs or {}
  local text = glyphs[glyph_status(vm.status)] or glyphs[vm.status]
  if type(text) == "string" and text ~= "" then
    return text
  end
  return "●"
end

-- The diff of a vm: what the tool did to each file, from the result's
-- display payload, else the preview an edit_file call carries.
local diff = require("rb.ui.renderers.tools.diff")
local function vm_diff(result, preview, input)
  if type(result) == "table" then
    local files = diff.from_display(result.display, input, M.as_called)
    if files then
      return files
    end
  end
  return diff.from_preview(preview, input, M.as_called, M.split_lines)
end

local function result_view(result, input)
  if type(result) ~= "table" then
    return nil
  end
  local text = M.output_text(result)
  local truncated = text:find("%[truncated:") ~= nil
    or text:find("%[tool output truncated:") ~= nil
  local images = type(result.images) == "table" and #result.images > 0 and result.images or nil
  return {
    text = text,
    is_error = result.is_error == true,
    lines = #M.split_lines(text),
    truncated = truncated,
    images = images,
    diff = vm_diff(result, nil, input),
    display = type(result.display) == "table" and result.display or nil,
    modified_by = type(result.modified_by) == "table" and result.modified_by or nil,
  }
end

-- Build the vm of one call. `spec` names the pieces: `id`, `tool`, `input`,
-- `preview`, `result` (the result block) and the transcript's `ctx` (fold,
-- grouped shapes, exploration). The transcript's correlation has already
-- attached the result by the time a card draws.
--
-- The vm is one plain table with `id` and `_rev`, which stand for the whole
-- of it in the wrapper's cache: the revision moves whenever any field a hook
-- may read does. `summary` carries the `tool.summary` chain's answer once it
-- has run, and is part of the revision. `summary_only` builds the vm the
-- `tool.summary` chain itself sees: the call without its result, so the
-- summary of what was asked does not redraw when the answer arrives.
local function build_vm(spec, summary, summary_only)
  local ctx = spec.ctx or {}
  local tools = tool_options()
  local per = per_tool(tools, spec.tool)
  local input = decode_input(spec.input)
  local status = summary_only and call_status(spec.input, nil)
    or call_status(spec.input, spec.result)
  local label = rb.ui.tool_label(spec.tool)
  if spec.tool == "use_skill" and label == "Use skill" then
    if status == "ok" and structured.skill_name(M.output_text(spec.result)) then
      label = "Used skill"
    elseif input and (input.skill == nil or input.skill == "") then
      label = "List skills"
    end
  elseif spec.tool == "spawn_apply" and label == "Apply agent changes"
    and type(input) == "table" and input.discard == true then
    label = "Discard agent changes"
  end
  if per and type(per.label) == "string" and per.label ~= "" then
    label = per.label
  end

  local fold
  if type(ctx.fold) == "table" then
    fold = { foldable = ctx.fold.foldable == true, open = ctx.fold.open ~= false }
  else
    fold = { foldable = false, open = true }
  end
  if per and (per.fold == "open" or per.fold == "closed") then
    fold.open = per.fold == "open"
  end

  local grouped = nil
  if ctx.grouped_launch then
    grouped = "launch"
  elseif ctx.grouped_agent_call then
    grouped = "agent_call"
  elseif ctx.exploration_child then
    grouped = "exploration"
  end

  local vm = {
    v = 1,
    id = spec.id,
    tool = spec.tool,
    label = label,
    status = status,
    input = input,
    summary = summary,
    preview = type(spec.preview) == "string" and spec.preview ~= "" and spec.preview or nil,
    fold = fold,
    grouped = grouped,
    reviewing = ctx.tool_status == "reviewing" or nil,
    elapsed_ms = nil,
  }
  if not summary_only then
    vm.result = result_view(spec.result, input)
    vm.diff = vm.result and vm.result.diff or vm_diff(nil, vm.preview, input)
    -- A launch-grouped child carries its launch state: `launched` is true
    -- once the group confirmed the start, false once it answered another
    -- way, nil while it is still starting.
    if grouped == "launch" then
      vm.launched = ctx.group_launch_success == true and true or (vm.result and false or nil)
    end
    local display = vm.result and vm.result.display or nil
    local approval = type(display) == "table" and display.auto_approval or nil
    if type(approval) == "table" and type(approval.reviewer) == "string" then
      vm.auto_approval = { reviewer = approval.reviewer, sentence = approval.reason }
    end
  end

  -- The revision: one string over every field a hook may read.
  local parts = {
    "v1", spec.tool, label, status,
    hpart(vm.preview),
    hpart(json_of(vm.input)),
    tostring(fold.foldable) .. "/" .. tostring(fold.open),
    grouped or "", tostring(vm.reviewing),
  }
  if not summary_only then
    parts[#parts + 1] = table.concat({
      tostring(vm.launched),
      vm.auto_approval and vm.auto_approval.reviewer or "",
      vm.result and table.concat({
        hpart(vm.result.text),
        tostring(vm.result.is_error),
        tostring(vm.result.lines),
        tostring(vm.result.truncated),
        tostring(vm.result.images and #vm.result.images or 0),
        tostring(vm.result.modified_by and table.concat(vm.result.modified_by, ",") or ""),
      }, "|") or "",
      vm.diff and hpart(json_of(vm.diff)) or "",
    }, "\2")
    if summary ~= nil then
      parts[#parts + 1] = hpart(summary)
    end
  end
  vm._rev = tostring(rb.ui.text.hash(table.concat(parts, "\1"))) .. (summary_only and "s" or "")
  return vm
end

-- ---------------------------------------------------------------------------
-- The generic summary
-- ---------------------------------------------------------------------------

-- Last-resort header summary: the one value a call holds, or a key/value
-- dump of them all. The family modules name the tools whose summary reads
-- better than this (the shell's command, a file tool's path, a search's
-- pattern) through `dispatch.summary`.
local function generic_summary(input)
  if input == nil then
    return ""
  end
  if type(input) ~= "table" then
    return M.truncate_chars((tostring(input):gsub("%s+", " ")), 120)
  end
  local keys = {}
  for key in pairs(input) do
    keys[#keys + 1] = key
  end
  if #keys == 1 then
    local value = input[keys[1]]
    if type(value) == "string" then
      return M.truncate_chars((value:gsub("%s+", " ")), 120)
    end
    return M.truncate_chars(tostring(keys[1]) .. ": " .. M.encode_value(value), 120)
  end
  return M.truncate_chars(M.encode_value(input), 120)
end

-- The per-tool built-ins the family modules fill: `summary` (a string for
-- the header), `header` (the compact card's spans), `card` (the compact
-- card's body rows), `result` (a result's rows) and `body` (a generic
-- card's preview body).
local dispatch = {
  summary = {},
  header = {},
  card = {},
  result = {},
  body = {},
}
M.dispatch = dispatch

-- ---------------------------------------------------------------------------
-- Output rows under the connector
-- ---------------------------------------------------------------------------

function M.gutter(opts, first)
  opts = opts or {}
  local pad = type(opts.connector_pad) == "string" and opts.connector_pad or "  "
  local connector = type(opts.connector) == "string" and opts.connector or "⎿"
  local indent = type(opts.indent) == "string" and opts.indent or "    "
  if first then
    return pad .. connector .. " "
  end
  return indent
end

function M.output_style(vm)
  if vm.result and vm.result.is_error then
    return "ui.tool.output.err"
  end
  return "ui.tool.output"
end

-- A result's text as connector rows. Collapsed: the first `collapsed_lines`
-- lines, each capped in characters, then the expand hint. Open: every line,
-- the middle elided past a cap with a count — unless `all` says the rows are
-- worth their length (an agent's answer or expanded details). `continued`
-- keeps the indentation when summary rows already drew the connector.
function M.output_rows(vm, ctx, text, all, continued)
  local opts = ctx.opts or {}
  local style = M.output_style(vm)
  local limit = collapsed_lines(opts, vm.tool)
  local open = vm.fold and vm.fold.open ~= false
  local lines = M.trim_lines(M.split_lines(text))
  if #lines == 0 then
    lines = { no_output_text(opts, vm.result and vm.result.is_error) }
  end

  local rows = {}
  if not open then
    local clipped_any = false
    for idx = 1, math.min(limit, #lines) do
      local clipped = M.truncate_chars(lines[idx], COLLAPSED_LINE_CHARS)
      if clipped ~= lines[idx] then
        clipped_any = true
      end
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = M.gutter(opts, idx == 1 and not continued), style = "ui.tool.connector" },
          { text = clipped, style = style },
        },
      }
    end
    local hidden = #lines - math.min(limit, #lines)
    if hidden > 0 or clipped_any then
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = M.gutter(opts, false) .. "… ", style = "ui.tool.hint" },
          { text = expand_hint(opts, hidden > 0 and hidden or nil), style = "ui.tool.hint" },
        },
      }
    end
    return rows
  end

  local shown = {}
  if all or #lines <= MAX_RESULT_LINES then
    for _, line in ipairs(lines) do
      shown[#shown + 1] = { text = line }
    end
  else
    local head = math.ceil(MAX_RESULT_LINES / 2)
    local tail = MAX_RESULT_LINES - head
    for idx = 1, head do
      shown[#shown + 1] = { text = lines[idx] }
    end
    shown[#shown + 1] = { hidden = #lines - head - tail }
    for idx = #lines - tail + 1, #lines do
      shown[#shown + 1] = { text = lines[idx] }
    end
  end
  for idx, entry in ipairs(shown) do
    if entry.hidden then
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = M.gutter(opts, false) .. "… ", style = "ui.tool.hint" },
          { text = string.format("%d lines hidden", entry.hidden), style = "ui.tool.hint" },
        },
      }
    else
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = M.gutter(opts, idx == 1 and not continued), style = "ui.tool.connector" },
          { text = entry.text, style = style },
        },
      }
    end
  end
  return rows
end

-- The compact card's folded result tail, shared by the read and search
-- families: nothing until the fold opens ("Show details"), then the output —
-- a failed call keeps its last lines — with the toggle hints. `code_rows`,
-- when given, maps "N<TAB>text" lines to their spans (read_file's numbered,
-- highlighted content); the gutter is prepended here.
function M.compact_tail(vm, ctx, text, code_rows)
  local opts = ctx.opts or {}
  local failed = vm.result and vm.result.is_error == true
  local open = vm.fold and vm.fold.open ~= false
  local width = math.max(1, card_width(ctx) - 4)
  local rows = {}
  local function row(body, first, row_style)
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = M.gutter(opts, first), style = row_style or "ui.tool.connector" },
        {
          text = open and body or rb.ui.text.ellipsize(body:gsub("%c", " "), width),
          style = row_style or (failed and "ui.tool.output.err" or "ui.tool.summary"),
        },
      },
    }
  end
  if not (failed or open) then
    row(details_hint(opts, true), true, "ui.tool.hint")
    return rows
  end
  text = tostring(text or "")
  if text:sub(-1) == "\n" then
    text = text:sub(1, -2)
  end
  local lines = M.split_lines(text)
  local shown = open and #lines or math.min(#lines, 3)
  local first = open and 1 or #lines - shown + 1
  local code = code_rows and code_rows(lines) or nil
  for i = first, first + shown - 1 do
    local hit = code and code[i] or nil
    if hit then
      local spans = { { text = M.gutter(opts, i == first), style = "ui.tool.connector" } }
      for _, span in ipairs(hit) do
        spans[#spans + 1] = span
      end
      rows[#rows + 1] = { kind = "line", spans = spans }
    else
      row(lines[i], i == first)
    end
  end
  if #lines == 0 then
    row(no_output_text(opts, failed), true)
  end
  if #lines > shown then
    row(expand_hint(opts, #lines - shown), false, "ui.tool.hint")
  elseif not open and #lines > 0 then
    -- A wide logical line is clipped even when no line was omitted.
    for _, line in ipairs(lines) do
      if rb.ui.text.width(line) > width then
        row(details_hint(opts, true), false, "ui.tool.hint")
        break
      end
    end
  end
  if open then
    row(details_hint(opts, false), false, "ui.tool.hint")
  end
  return rows
end

-- ---------------------------------------------------------------------------
-- Notices: harness-origin pauses are not tool cards at all
-- ---------------------------------------------------------------------------

local function structured_display(result)
  local display = type(result) == "table" and result.display
  if type(display) ~= "table" then
    return nil
  end
  if display.source ~= "rustbucket" then
    return nil
  end
  return display
end

-- A `selfdev_reload` call: the `update-ui` component draws it (what the
-- swap waits for, the switch, the reconnect, the outcome). Without that
-- component, one line and the outcome.
local function reload_notice(result)
  local display = structured_display(result)
  if not display or display.kind ~= "selfdev_reload" then
    return nil
  end
  local update = package.loaded["rb.ui.update"]
  if type(update) == "table" and type(update.reload_card) == "function" then
    local node = update.reload_card(display, M.output_text(result))
    if node then
      return node
    end
  end
  local waiting = display.phase == "parked" or display.phase == "pending"
  local failed = display.phase == "error"
  if not waiting and not failed and display.phase ~= "complete" then
    return nil
  end
  local title = waiting and "Reloading daemon…" or (failed and "Reload failed" or "Daemon reloaded")
  local rows = {
    {
      kind = "line",
      spans = {
        { text = "rb · ", style = "ui.tool.notice" },
        { text = title, style = waiting and "ui.tool.notice"
          or (failed and "ui.tool.output.err" or "ui.tool.glyph.ok") },
      },
    },
  }
  if not waiting then
    rows[#rows + 1] = {
      kind = "line",
      spans = { { text = M.output_text(result), style = "ui.tool.notice" } },
    }
  end
  return { kind = "vstack", children = rows }
end

local function guidance_notice(result)
  local display = structured_display(result)
  if not display or (display.kind ~= "guidance_changed" and display.kind ~= "lifecycle_paused") then
    return nil
  end
  return {
    kind = "vstack",
    children = {
      { kind = "line", spans = { { text = "rb · Tools paused", style = "ui.tool.notice" } } },
      {
        kind = "line",
        spans = {
          {
            text = display.kind == "lifecycle_paused"
              and "Daemon reload paused the remaining calls; nothing ran."
              or "New guidance arrived; nothing in this batch ran.",
            style = "ui.tool.notice",
          },
        },
      },
    },
  }
end

-- ---------------------------------------------------------------------------
-- The built-ins
-- ---------------------------------------------------------------------------

-- `tool.summary`: the family's summary when it has one, the generic dump
-- otherwise. The vm this answers for carries no `summary` of its own; a hook
-- that decorates asks through `ctx.default()`.
local function builtin_summary(vm)
  local family = dispatch.summary[vm.tool]
  local text = family and family(vm.input, vm.tool) or nil
  if type(text) ~= "string" then
    text = generic_summary(vm.input)
  end
  return text
end

-- The compact card applies: one of the compact tools, its input whole, not a
-- launch-grouped child, and its result's display payload holding nothing the
-- card would hide.
local function compact_applies(vm)
  if not COMPACT_TOOLS[vm.tool] or vm.input == nil then
    return false
  end
  if vm.grouped == "launch" then
    return false
  end
  local display = vm.result and vm.result.display
  if type(display) == "table" then
    for key in pairs(display) do
      if key ~= "auto_approval" then
        return false
      end
    end
  end
  return true
end
M.compact_applies = compact_applies

-- The collapsed-line budget of one tool, as `collapsed_lines` and the
-- tool's own override say it.
function M.collapsed_lines(opts, tool)
  return collapsed_lines(opts or {}, tool)
end

-- The compact card's header: a verb in the label's place, then the summary
-- (a command keeps its bash tokens). `prefix` is the family's exploring
-- note ("Exploring · "); `summary` overrides the vm's summary (the shell's
-- command, without the workdir note the open card carries instead).
function M.compact_header(vm, ctx, verb, prefix, summary)
  local opts = ctx.opts or {}
  local failed = vm.result and vm.result.is_error == true
  local spans = {}
  if vm.grouped ~= "exploration" then
    spans[#spans + 1] = {
      text = M.glyph_text(vm, opts) .. " ",
      style = M.glyph_style(vm.status) .. (vm.result and "+body.em" or ""),
    }
  end
  local label = (prefix or "") .. verb
  spans[#spans + 1] = { text = label .. " ", style = "ui.tool.label" .. (vm.result and "+body.em" or "") }
  local text = (summary or vm.summary or ""):gsub("%c", " ")
  local shown = rb.ui.text.ellipsize(text, math.max(1, card_width(ctx) - #label - 3))
  if vm.tool == "shell" or vm.tool == "bash" then
    local tokens = rb.ui.highlight.lines("bash", shown)
    if tokens and tokens[1] then
      for _, token in ipairs(rb.ui.markdown.shell_tokens(tokens[1])) do
        spans[#spans + 1] = {
          text = token.text,
          style = token.group and rb.ui.markdown.syntax_style(token.group) or "ui.tool.cmd",
        }
      end
      return spans
    end
  end
  spans[#spans + 1] = {
    text = shown,
    style = failed and "ui.tool.output.err" or "ui.tool.summary",
  }
  return spans
end

-- The header's suffixes: what the call is doing beyond the summary.
local function append_header_suffixes(spans, vm, ctx)
  local opts = ctx.opts or {}
  if vm.grouped == "launch" then
    local label = vm.launched and "launched" or (vm.result and "unconfirmed" or "launching")
    spans[#spans + 1] = { text = " · " .. label, style = M.glyph_style(vm.status) }
  end
  if vm.result and vm.result.is_error and compact_applies(vm) then
    spans[#spans + 1] = { text = " · error", style = "ui.tool.output.err" }
  end
  if vm.reviewing then
    spans[#spans + 1] = { text = " · reviewing", style = "ui.tool.auto" }
  end
  local patched = vm.result and vm.result.modified_by
  if type(patched) == "table" and #patched > 0 then
    spans[#spans + 1] = {
      text = " · changed by " .. table.concat(patched, ", "),
      style = "ui.tool.auto",
    }
  end
  if vm.auto_approval then
    local format = (opts.text and opts.text.auto_approval) or "Auto-classifier approved · %s"
    spans[#spans + 1] = {
      text = " · " .. string.format(format, vm.auto_approval.reviewer),
      style = "ui.tool.auto",
    }
  end
end

-- The generic header: the status glyph, the tool's label, then the summary
-- (a shell command keeps its prompt). Grouped calls drop the glyph and the
-- label: the group's heading already names them.
local function generic_header_spans(vm, ctx)
  local opts = ctx.opts or {}
  local spans = {}
  local grouped = vm.grouped ~= nil
  if not grouped then
    spans[#spans + 1] = { text = M.glyph_text(vm, opts) .. " ", style = M.glyph_style(vm.status) }
    spans[#spans + 1] = { text = vm.label, style = "ui.tool.label" }
  end
  if vm.status == "streaming" then
    local pad = type(opts.streaming_text) == "string" and opts.streaming_text or "…"
    spans[#spans + 1] = { text = grouped and pad or ("  " .. pad), style = "ui.tool.summary" }
    return spans
  end
  local summary = vm.summary or ""
  if summary == "" and grouped then
    summary = vm.label
  end
  if summary ~= "" then
    if not grouped then
      spans[#spans + 1] = { text = "  ", style = "ui.tool.summary" }
    end
    if vm.tool == "shell" or vm.tool == "bash" then
      spans[#spans + 1] = {
        text = type(opts.shell_prompt) == "string" and opts.shell_prompt or "$ ",
        style = "ui.tool.prompt",
      }
      spans[#spans + 1] = { text = summary, style = "ui.tool.cmd" }
    else
      spans[#spans + 1] = { text = summary, style = "ui.tool.summary" }
    end
  end
  return spans
end

-- `tool.header`: the family's compact header when the compact card applies,
-- the generic header otherwise, then the shared suffixes.
local function builtin_header(vm, ctx)
  local spans
  if compact_applies(vm) and dispatch.header[vm.tool] then
    spans = dispatch.header[vm.tool](vm, ctx)
  end
  if type(spans) ~= "table" then
    spans = generic_header_spans(vm, ctx)
  end
  append_header_suffixes(spans, vm, ctx)
  return spans
end

-- The `tool.result` chain around the built-in, for the rows a card folds in
-- and for a result card of its own.
local builtin_result_rows -- forward: the card's built-in calls through it

-- `tool.result`: the family's rows when it has one for the tool, the
-- connector rows of the result's text otherwise. A result that carries an
-- edit_file payload under another name (legacy transcripts) draws that
-- summary line too.
local function builtin_result(vm, ctx)
  local family = dispatch.result[vm.tool]
  local rows = family and family(vm, ctx) or nil
  if type(rows) ~= "table" and dispatch.edit_summary then
    local text = vm.result and vm.result.text or ""
    if vm.tool ~= "edit_file" and text:find("@@edit_file@@", 1, true) then
      rows = { {
        kind = "line",
        spans = {
          { text = M.gutter(ctx.opts, true), style = "ui.tool.connector" },
          { text = dispatch.edit_summary(text), style = "ui.tool.summary" },
        },
      } }
    end
  end
  if type(rows) == "table" then
    return rows
  end
  return M.output_rows(vm, ctx, vm.result and vm.result.text or "")
end

-- The write preview and the diff rows of a generic card's body: what the
-- call will do (or did) once its result or preview says so. A closed fold
-- shows the header alone. A body family that answers nil declines the card
-- (a write whose diff exists shows the diff instead).
local function generic_body_rows(vm, ctx)
  local rows = {}
  if not vm.fold.open then
    return rows
  end
  local family = dispatch.body[vm.tool]
  if family then
    local family_rows = family(vm, ctx)
    if type(family_rows) == "table" then
      for _, row in ipairs(family_rows) do
        rows[#rows + 1] = row
      end
      return rows
    end
  end
  if vm.diff then
    for _, row in ipairs(diff.rows(vm.diff, ctx.opts or {}, card_width(ctx))) do
      rows[#rows + 1] = row
    end
    return rows
  end
  if vm.preview then
    -- An unknown preview format: surface it dimmed rather than dropping it.
    rows[#rows + 1] = { kind = "text", text = vm.preview, style = "ui.tool.summary" }
  end
  return rows
end

-- `tool.call`: the whole card. The header runs through `tool.header`; a
-- compact tool folds its result in through `tool.result`; every other tool
-- shows the preview or the diff of what it will do or did.
local function builtin_card(vm, ctx)
  local spans = rb.ui.hook.call("tool.header", vm.tool, vm, builtin_header, card_width(ctx))
  local header = { kind = "line", spans = type(spans) == "table" and spans or {} }
  -- The hook wrapper tagged the spans array with its identity; the line
  -- built from them carries it, so `/inspect` names the hook that drew it.
  if type(spans) == "table" and type(spans.src) == "string" then
    header.src = spans.src
  end
  local rows = { header }
  if compact_applies(vm) then
    vm.compact = true
    local family = dispatch.card[vm.tool]
    if family then
      for _, row in ipairs(family(vm, ctx) or {}) do
        rows[#rows + 1] = row
      end
    end
    if vm.result then
      local result_rows = builtin_result_rows(vm, ctx)
      for _, row in ipairs(result_rows) do
        -- Each row inherits the tag of the `tool.result` hook that made them.
        if type(row) == "table" and row.src == nil and type(result_rows.src) == "string" then
          row.src = result_rows.src
        end
        rows[#rows + 1] = row
      end
    end
  else
    for _, row in ipairs(generic_body_rows(vm, ctx)) do
      rows[#rows + 1] = row
    end
  end
  return { kind = "card", style = "ui.tool.output", children = rows }
end

function builtin_result_rows(vm, ctx, width)
  local w = width or card_width(ctx)
  if w < 8 then
    w = 80
  end
  return rb.ui.hook.call("tool.result", vm.tool, vm, builtin_result, w)
end

-- ---------------------------------------------------------------------------
-- Ownership: which card draws the result
-- ---------------------------------------------------------------------------

-- The calls whose card owns their result, by call id: a hook-drawn card, a
-- hidden tool, a notice or a compact card draws (or replaces) it, so the
-- result draws no card of its own.
local owns_result = {}

-- Whether a `tool.call` hook stands for a tool name, for a result on its own
-- (an orphan): its call is not in view, but its card would own it.
local function hooked_tool(name)
  for _, hook in ipairs(rb.ui.hook.list()) do
    if hook.name == "tool.call" and (hook.key == name or hook.key == "*") then
      return true
    end
  end
  return false
end

-- ---------------------------------------------------------------------------
-- The renderers
-- ---------------------------------------------------------------------------

local EMPTY_CARD = { kind = "vstack", children = {} }

rb.ui.renderer.register("content.tool_use", {
  label = "Tool Use",
  render = function(block, ctx)
    ctx = ctx or {}
    local notice = reload_notice(ctx.result) or guidance_notice(ctx.result)
    if notice then
      if block.id then
        owns_result[block.id] = true
      end
      return notice
    end
    local tools = tool_options()
    local per = per_tool(tools, block.name)
    if per and per.hide == true then
      if block.id then
        owns_result[block.id] = true
      end
      return EMPTY_CARD
    end

    -- The summary chain first: its answer is part of the card's vm.
    local spec = {
      id = block.id,
      tool = block.name or "*",
      input = block.input,
      preview = block.preview,
      result = ctx.result,
      ctx = ctx,
    }
    local summary = rb.ui.hook.call("tool.summary", spec.tool,
      build_vm(spec, nil, true), builtin_summary, card_width(ctx))
    if type(summary) ~= "string" then
      summary = ""
    end
    local vm = build_vm(spec, summary)

    local node = rb.ui.hook.call("tool.call", spec.tool, vm, builtin_card, card_width(ctx))
    if block.id then
      local owned = false
      if node == false or compact_applies(vm) then
        owned = true
      elseif type(node) == "table" then
        owned = node.src ~= nil
      end
      owns_result[block.id] = owned
    end
    if node == false then
      return EMPTY_CARD
    end
    return type(node) == "table" and node or nil
  end,
})

rb.ui.renderer.register("content.tool_result", {
  label = "Tool Result",
  render = function(block, ctx)
    if block.tool_name == "preview_excalidraw" then return nil end
    ctx = ctx or {}
    if ctx.inline_tool and owns_result[block.tool_use_id] then
      return nil
    end
    local notice = reload_notice(block) or guidance_notice(block)
    if notice then
      return notice
    end
    if not ctx.inline_tool then
      local tools = tool_options()
      local per = per_tool(tools, block.tool_name)
      if (per and per.hide == true) or hooked_tool(block.tool_name) then
        return nil
      end
    end

    -- A read of a picture shows the picture's chip (the transcript draws it
    -- under the call), so there is no card to add.
    if block.is_error ~= true and block.tool_name == "read_file"
      and type(block.images) == "table" and #block.images > 0 then
      return nil
    end

    -- A result without a tool's name (a legacy transcript) hooks as `*`.
    local spec = {
      id = block.tool_use_id,
      tool = block.tool_name or ctx.tool_name or "*",
      input = block.input or ctx.tool_input,
      preview = nil,
      result = block,
      ctx = ctx,
    }
    local vm = build_vm(spec, nil)
    local rows = builtin_result_rows(vm, ctx, card_width(ctx))
    if type(rows) ~= "table" then
      return nil
    end
    if type(rows.src) == "string" then
      for _, row in ipairs(rows) do
        if type(row) == "table" and row.src == nil then
          row.src = rows.src
        end
      end
    end
    return { kind = "card", style = "ui.tool.output", children = rows }
  end,
})

-- ---------------------------------------------------------------------------
-- The family built-ins
-- ---------------------------------------------------------------------------

require("rb.ui.renderers.tools.shell").install(M, dispatch, diff)
require("rb.ui.renderers.tools.files").install(M, dispatch, diff)
require("rb.ui.renderers.tools.search").install(M, dispatch, diff)
require("rb.ui.renderers.tools.web").install(M, dispatch, diff)
require("rb.ui.renderers.tools.agents").install(M, dispatch, diff)
structured.install(M, dispatch)

return M
