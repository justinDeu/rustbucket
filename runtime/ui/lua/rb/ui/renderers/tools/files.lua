-- The file family of the tool surface (`runtime/doc/surfaces.md`, "tool"):
-- `read_file`, `write_file` and `edit_file`. A read folds its content into
-- the call's card; a write shows the file's start as a preview; an edit
-- shows its diff (the diff module draws it) and a one-line result. Installs
-- the family's built-ins into the dispatch table the surface's init.lua
-- owns: `require("rb.ui.renderers.tools.files").install(M, dispatch, diff)`.

local M = {}

-- Maximum content lines shown in a write_file card's inline preview.
local WRITE_PREVIEW_LINES = 12

-- The header summary: the path as the call named it, with the lines a read
-- asked for. Dumping the raw args table would be noise (write_file's
-- `content`, edit_file's old/new strings) — the payload renders as a diff or
-- preview body instead.
local function path_summary(T, input, tool_name)
  local path = T.input_path(input)
  if not path then
    return nil
  end
  if tool_name == "read_file" and type(input) == "table" then
    local offset = tonumber(input.offset)
    local limit = tonumber(input.limit)
    if offset and limit then
      path = path .. "  (lines " .. offset .. "–" .. (offset + limit - 1) .. ")"
    elseif offset then
      path = path .. "  (from line " .. offset .. ")"
    elseif limit then
      path = path .. "  (first " .. limit .. " lines)"
    end
  end
  return T.truncate_chars(path, 120)
end

-- A read's content rows for the compact tail: the "N<TAB>text" lines the
-- tool numbers, colored by the file's language, the number dim.
local function read_code_rows(T, diff, vm)
  return function(lines)
    local lang = rb.ui.highlight.language_for_path(T.input_path(vm.input) or "")
    local at, nums, bodies = {}, {}, {}
    for i, text in ipairs(lines) do
      local number, body = text:match("^(%d+)\t(.*)$")
      if number then
        at[#at + 1], nums[#nums + 1], bodies[#bodies + 1] = i, number, body
      end
    end
    if not (lang and #bodies > 0) then
      return nil
    end
    local tokens = rb.ui.highlight.stream(lang, bodies)
    local code = {}
    for k, i in ipairs(at) do
      local spans = { { text = string.format("%5s ", nums[k]), style = "ui.tool.summary" } }
      local token_row = tokens and tokens[k]
      if token_row then
        for _, span in ipairs(diff.token_spans(token_row)) do
          spans[#spans + 1] = span
        end
      else
        spans[#spans + 1] = { text = bodies[k], style = "ui.tool.output" }
      end
      code[i] = spans
    end
    return code
  end
end

-- The first line of an edit result, before its diff payload: the sentence
-- that says what the edit did.
local function edit_summary(text)
  return tostring(text):match("^([^\n]+)") or "edit applied"
end

function M.install(T, dispatch, diff)
  for _, name in ipairs({ "read_file", "write_file", "edit_file" }) do
    dispatch.summary[name] = function(input)
      return path_summary(T, input, name)
    end
  end

  -- The compact header: a read that has not answered yet is exploring.
  dispatch.header.read_file = function(vm, ctx)
    local prefix
    if vm.grouped == "exploration" then
      prefix = nil
    else
      prefix = vm.result and "Explored · " or "Exploring · "
    end
    return T.compact_header(vm, ctx, "Read", prefix)
  end

  -- write_file: the content as a +-gutter preview — the write analog of
  -- edit_file's inline diff, and what the approval prompt points at with
  -- "content shown in the transcript above". Capped so a large file does
  -- not flood the transcript; the fold hides it.
  dispatch.body.write_file = function(vm, ctx)
    -- A diff (the call's preview, or a result that carries one) is the
    -- authoritative shape of the write: it shows instead of the content.
    if vm.diff then
      return nil
    end
    local input = vm.input
    if type(input) ~= "table" then
      return {}
    end
    local content = input.content or input.text
    if type(content) ~= "string" or content == "" then
      return {}
    end
    local opts = ctx.opts or {}
    local diff_opts = opts.diff or {}
    local indent = string.rep(" ", math.max(0, tonumber(diff_opts.indent) or 2))
    local lines = T.trim_lines(T.split_lines(content))
    local shown = math.min(#lines, WRITE_PREVIEW_LINES)
    local rows = {}
    if shown == 0 then
      return rows
    end
    local lang = rb.ui.highlight.language_for_path(T.input_path(input) or "")
    local shown_lines = {}
    for idx = 1, shown do
      shown_lines[idx] = lines[idx]
    end
    local tokens = lang and rb.ui.highlight.stream(lang, shown_lines) or nil
    for idx = 1, shown do
      local spans = {
        { text = indent, style = "body" },
        { text = "+ ", style = "diff.ins.gutter" },
      }
      if tokens then
        for _, span in ipairs(diff.token_spans(tokens[idx])) do
          spans[#spans + 1] = span
        end
      else
        spans[#spans + 1] = { text = lines[idx], style = "diff.ins" }
      end
      rows[#rows + 1] = {
        kind = "line",
        style = tokens and "diff.ins.line" or nil,
        spans = spans,
      }
    end
    if #lines > shown then
      rows[#rows + 1] = {
        kind = "line",
        spans = {
          { text = indent .. "… ", style = "ui.tool.hint" },
          { text = string.format("%d more lines", #lines - shown), style = "ui.tool.hint" },
        },
      }
    end
    return rows
  end

  -- A read's result: folded into the call's card (the content, highlighted,
  -- once the fold opens), or a summary line of its own — the content itself
  -- is noise under a call the user can open.
  dispatch.result.read_file = function(vm, ctx)
    if vm.compact then
      return T.compact_tail(vm, ctx, vm.result.text, read_code_rows(T, diff, vm))
    end
    local summary = path_summary(T, vm.input, "read_file") or "(file content)"
    return {
      {
        kind = "line",
        spans = {
          { text = T.gutter(ctx.opts, true), style = "ui.tool.connector" },
          { text = summary, style = "ui.tool.summary" },
        },
      },
    }
  end

  -- An edit's result: the diff was already shown in the call's card, so
  -- here only the sentence that says what the edit did.
  dispatch.result.edit_file = function(vm, ctx)
    if vm.result.is_error then
      return nil
    end
    return {
      {
        kind = "line",
        spans = {
          { text = T.gutter(ctx.opts, true), style = "ui.tool.connector" },
          { text = edit_summary(vm.result.text), style = "ui.tool.summary" },
        },
      },
    }
  end
  -- A result that carries an edit payload under another name (a legacy
  -- transcript) draws the same sentence.
  dispatch.edit_summary = edit_summary
end

return M
