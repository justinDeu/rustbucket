-- The search family of the tool surface (`runtime/doc/surfaces.md`,
-- "tool"): `grep` and `glob`, whose cards fold the matches in and count them
-- in one line. Installs the family's built-ins into the dispatch table the
-- surface's init.lua owns: `require("rb.ui.renderers.tools.search").install(M,
-- dispatch, diff)`.

local M = {}

-- The header summary: the pattern, then where it searches and how it is
-- narrowed. Returns nil when there is no pattern (a partial or malformed
-- call), so the generic summary takes over.
local function search_summary(T, input, tool_name)
  if type(input) ~= "table" then
    return nil
  end
  local pattern = input.pattern
  if type(pattern) ~= "string" or pattern == "" then
    return nil
  end
  local parts = { T.truncate_chars((pattern:gsub("%s+", " ")), 80) }
  if type(input.path) == "string" and input.path ~= "" then
    parts[#parts + 1] = "in " .. input.path
  end
  if tool_name == "grep" then
    local filters = {}
    if type(input.glob) == "string" and input.glob ~= "" then
      filters[#filters + 1] = input.glob
    end
    if type(input.type) == "string" and input.type ~= "" then
      filters[#filters + 1] = "type " .. input.type
    end
    if input.case_insensitive == true then
      filters[#filters + 1] = "ignore case"
    end
    if input.multiline == true then
      filters[#filters + 1] = "multiline"
    end
    if input.output_mode == "content" then
      filters[#filters + 1] = "lines"
    elseif input.output_mode == "count" then
      filters[#filters + 1] = "counts"
    end
    if #filters > 0 then
      parts[#parts + 1] = "(" .. table.concat(filters, ", ") .. ")"
    end
  end
  return T.truncate_chars(table.concat(parts, "  "), 120)
end

-- Count what a grep or glob result holds, for the one-line summary. Mirrors
-- the formats in src/tools/grep.rs and src/tools/glob.rs: a path per line,
-- `path:N` rows in count mode, `path:line:text` for matches in content mode
-- and `path-line-text` for context lines. A trailing `[truncated: ...]`
-- paragraph is a note, not a result, and so is the `[tool output truncated:
-- ...]` line the daemon's transcript cap inserts.
local function summarize_search(T, tool_name, input, text)
  local lines = T.split_lines(text)
  local truncated = false
  local rows = {}
  for _, line in ipairs(lines) do
    if line:match("^%[truncated:") or line:match("^%[tool output truncated:") then
      truncated = true
    elseif line ~= "" and line ~= "--" then
      rows[#rows + 1] = line
    end
  end

  if text:match("^No matches found%.") or text:match("^No files found%.") then
    rows = {}
  end

  local function plural(n, word)
    return string.format("%d %s%s", n, word, n == 1 and "" or "s")
  end

  local summary
  if #rows == 0 then
    summary = tool_name == "glob" and "No files found" or "No matches found"
  elseif tool_name == "glob" then
    summary = plural(#rows, "file")
  else
    local mode = type(input) == "table" and input.output_mode or nil
    if mode == "content" then
      local matches, files, seen = 0, 0, {}
      for _, row in ipairs(rows) do
        local path = row:match("^(.-):%d+:")
        if path then
          matches = matches + 1
          if not seen[path] then
            seen[path] = true
            files = files + 1
          end
        end
      end
      summary = plural(matches, "matching line") .. " in " .. plural(files, "file")
    elseif mode == "count" then
      local matches = 0
      for _, row in ipairs(rows) do
        matches = matches + (tonumber(row:match(":(%d+)$")) or 0)
      end
      summary = plural(matches, "matching line") .. " in " .. plural(#rows, "file")
    else
      summary = plural(#rows, "file")
    end
  end
  if truncated then
    summary = summary .. " (truncated)"
  end
  return summary, rows
end

function M.install(T, dispatch, diff)
  for _, name in ipairs({ "grep", "glob" }) do
    dispatch.summary[name] = function(input)
      return search_summary(T, input, name)
    end

    -- The compact header: a search that has not answered yet is exploring.
    dispatch.header[name] = function(vm, ctx)
      local prefix
      if vm.grouped == "exploration" then
        prefix = nil
      else
        prefix = vm.result and "Explored · " or "Exploring · "
      end
      return T.compact_header(vm, ctx, name == "glob" and "List" or "Search", prefix)
    end

    dispatch.result[name] = function(vm, ctx)
      if vm.result.is_error then
        return nil
      end
      local text = vm.result.text
      if vm.compact then
        return T.compact_tail(vm, ctx, text)
      end
      -- A result card of its own: the count, and the rows once opened.
      local summary, rows = summarize_search(T, vm.tool, vm.input, text)
      local open = vm.fold.open
      local out = {
        {
          kind = "line",
          spans = {
            { text = T.gutter(ctx.opts, true), style = "ui.tool.connector" },
            { text = summary, style = "ui.tool.summary" },
            {
              text = (not open and #rows > 0) and "  · za to expand" or "",
              style = "ui.tool.hint",
            },
          },
        },
      }
      if open and #rows > 0 then
        for _, row in ipairs(T.output_rows(vm, ctx, table.concat(rows, "\n"))) do
          -- The count line owns the connector; every row continues it.
          row.spans[1].text = T.gutter(ctx.opts, false)
          out[#out + 1] = row
        end
      end
      return out
    end
  end
end

return M
