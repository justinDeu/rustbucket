-- The Markdown export of a session. `/export` and `rustbucket sessions export` call
-- `render(session)` and write what it returns. `session` is what
-- `rb.session.transcript()` returns. To change the format, put a file with
-- this module path in your config directory (`lua/rb/export/markdown.lua`)
-- and return a table with a `render` function, or require this module and
-- replace one of its functions before the export runs.
--
-- The text should start with `M.MARKER`: a later export replaces a file only
-- when the file starts with it. The host adds the line when it is missing.
local M = {}

---The first line of every export.
M.MARKER = "<!-- rustbucket export -->"

---The most characters of a tool input or output written in full.
M.TOOL_TEXT_MAX = 4000

local null = rb.json.null

-- A field that may be absent: JSON null reaches Lua as `rb.json.null`.
local function present(value)
  return value ~= nil and value ~= null
end

-- Characters Rust's `str::trim_end` strips besides ASCII white space.
local WIDE_SPACE = {
  "\u{85}", "\u{A0}", "\u{1680}", "\u{2000}", "\u{2001}", "\u{2002}", "\u{2003}", "\u{2004}",
  "\u{2005}", "\u{2006}", "\u{2007}", "\u{2008}", "\u{2009}", "\u{200A}", "\u{2028}", "\u{2029}",
  "\u{202F}", "\u{205F}", "\u{3000}",
}

---Remove white space from the end of a string, Unicode white space included.
---Scans back from the end once, so a long run of white space costs its length.
---@param text string
---@return string
function M.trim_end(text)
  local i = #text
  while i > 0 do
    local byte = text:byte(i)
    if byte == 32 or (byte >= 9 and byte <= 13) then
      i = i - 1
    elseif byte >= 0x80 then
      local cut = false
      for _, space in ipairs(WIDE_SPACE) do
        local n = #space
        if i >= n and text:sub(i - n + 1, i) == space then
          i = i - n
          cut = true
          break
        end
      end
      if not cut then
        break
      end
    else
      break
    end
  end
  return text:sub(1, i)
end

---`YYYY-MM-DD HH:MM UTC` for a unix time.
---@param unix integer
---@return string
function M.format_time(unix)
  unix = math.tointeger(unix) or math.floor(unix)
  local days = unix // 86400
  local secs = unix % 86400
  -- Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
  local z = days + 719468
  local era = z // 146097
  local doe = z % 146097
  local yoe = (doe - doe // 1460 + doe // 36524 - doe // 146096) // 365
  local doy = doe - (365 * yoe + yoe // 4 - yoe // 100)
  local mp = (5 * doy + 2) // 153
  local day = doy - (153 * mp + 2) // 5 + 1
  local month = mp < 10 and mp + 3 or mp - 9
  local year = yoe + era * 400 + (month <= 2 and 1 or 0)
  return string.format("%04d-%02d-%02d %02d:%02d UTC", year, month, day, secs // 3600, (secs % 3600) // 60)
end

---Text in a code fence long enough that nothing inside can close it,
---followed by a blank line.
---@param lang string
---@param text string
---@return string
function M.fenced(lang, text)
  local longest = 0
  for run in text:gmatch("`+") do
    longest = math.max(longest, #run)
  end
  local fence = string.rep("`", math.max(longest + 1, 3))
  return fence .. lang .. "\n" .. M.trim_end(text) .. "\n" .. fence .. "\n\n"
end

---The text, or its first TOOL_TEXT_MAX characters and a note on how many
---were left out.
---@param text string
---@return string
function M.capped(text)
  local total = utf8.len(text) or #text
  if total <= M.TOOL_TEXT_MAX then
    return text
  end
  local head = text:sub(1, (utf8.offset(text, M.TOOL_TEXT_MAX + 1) or (M.TOOL_TEXT_MAX + 1)) - 1)
  return string.format("%s\n[... %d more characters omitted]", head, total - M.TOOL_TEXT_MAX)
end

---`1536` as `1.5 KB`.
---@param bytes number
---@return string
function M.human_bytes(bytes)
  local kb = 1024
  if bytes < kb then
    return string.format("%d B", bytes)
  elseif bytes < kb * kb then
    return string.format("%.0f KB", bytes / kb)
  end
  return string.format("%.1f MB", bytes / (kb * kb))
end

---The media type without its `image/` prefix, however many times it is there.
---@param media_type string
---@return string
function M.media_subtype(media_type)
  while media_type:sub(1, 6) == "image/" do
    media_type = media_type:sub(7)
  end
  return media_type
end

---One line that says what an image is.
---@param image table
---@return string
function M.describe_image(image)
  local name = present(image.name) and image.name or "image"
  return string.format(
    "%s (%dx%d %s, %s)",
    name,
    image.width,
    image.height,
    M.media_subtype(image.media_type),
    M.human_bytes(image.bytes)
  )
end

-- The input of a call as pretty JSON. The host sends it as `input_text` so
-- an integer above i64::MAX keeps its digits; a transcript from
-- `rb.session.transcript()` has none, and the value is encoded here.
local function pretty_input(block)
  if type(block.input_text) == "string" then
    return block.input_text
  end
  return rb.json.encode(block.input, { pretty = true })
end

---The lines at the top of the export, up to and including the rule under
---the metadata.
---@param session table
---@return string
function M.header(session)
  local out = { M.MARKER, "\n\n", "# ", session.title, "\n\n" }
  out[#out + 1] = "- Session: `" .. session.id .. "`\n"
  if present(session.working_dir) then
    out[#out + 1] = "- Directory: `" .. session.working_dir .. "`\n"
  end
  out[#out + 1] = "- Model: " .. session.provider_name .. " / " .. session.model_name .. "\n"
  out[#out + 1] = "- Started: " .. M.format_time(session.created_at) .. "\n"
  out[#out + 1] = "- Updated: " .. M.format_time(session.updated_at) .. "\n"
  out[#out + 1] = "- Messages: " .. #session.messages .. "\n\n---\n\n"
  return table.concat(out)
end

---One content block as Markdown, or nil to leave it out. `asked` maps a
---tool call id to the input the model asked for, as pretty JSON text.
---@param block table
---@param asked table<string, any>
---@return string?
function M.block(block, asked)
  local kind = block.type
  if kind == "text" then
    return M.trim_end(block.text) .. "\n\n"
  elseif kind == "tool_use" then
    return "**Tool call:** `" .. block.name .. "`\n\n" .. M.fenced("json", M.capped(pretty_input(block)))
  elseif kind == "tool_result" then
    local out = {}
    local name = present(block.tool_name) and block.tool_name or "tool"
    local note = block.is_error and " (error)" or ""
    local ran, was_asked = block.input, asked[block.tool_use_id]
    if present(ran) and was_asked ~= nil and pretty_input(block) ~= was_asked then
      out[#out + 1] = "**Ran with the user's edited input:** `" .. name .. "`\n\n"
      out[#out + 1] = M.fenced("json", M.capped(pretty_input(block)))
    end
    out[#out + 1] = "**Tool result:** `" .. name .. "`" .. note .. "\n\n"
    out[#out + 1] = M.fenced("", M.capped(block.output))
    -- The pictures stay in the session's blob store.
    for _, image in ipairs(block.images or {}) do
      out[#out + 1] = "**Image:** " .. M.describe_image(image) .. "\n\n"
    end
    return table.concat(out)
  elseif kind == "image" then
    return "**Image:** " .. M.describe_image(block) .. "\n\n"
  elseif kind == "file_mention" then
    return string.format("**Attached file:** `%s` (%d lines)\n\n", block.path, block.line_count)
  elseif kind == "skill_invocation" then
    local args = present(block.args) and block.args or ""
    return "**Skill:** `" .. M.trim_end("/" .. block.name .. " " .. args) .. "`\n\n"
  elseif kind == "monitor_notice" then
    return string.format("**Monitor** `%s` (`%s`) %s\n\n", block.id, block.command, block.status)
  elseif kind == "agent_notice" then
    return string.format("**Agent** `%s` (`%s`) %s\n\n", block.agent, block.id, block.status)
      .. M.fenced("", M.capped(block.output))
  elseif kind == "reminder" then
    return string.format("**Note** `%s` from `%s`\n\n", block.kind, block.source)
      .. M.fenced("", M.capped(block.text))
  end
  -- Reasoning is the model's scratch space, and often opaque. The other
  -- blocks (compaction, jobs, resources, kinds a later version adds) are
  -- not part of the export.
  return nil
end

---One message: its heading, then its blocks.
---@param message table
---@param asked table<string, any>
---@return string
function M.message(message, asked)
  local out = { "## " .. message.role .. "\n\n" }
  for _, block in ipairs(message.content) do
    out[#out + 1] = M.block(block, asked)
  end
  return table.concat(out)
end

---The export of a session as Markdown.
---@param session table What `rb.session.transcript()` returns.
---@return string
function M.render(session)
  -- What each call asked for, by id. A result whose input differs ran with a
  -- version the user edited at the approval.
  local asked = {}
  for _, message in ipairs(session.messages) do
    for _, block in ipairs(message.content) do
      if block.type == "tool_use" then
        asked[block.id] = pretty_input(block)
      end
    end
  end
  local out = { M.header(session) }
  for _, message in ipairs(session.messages) do
    out[#out + 1] = M.message(message, asked)
  end
  return table.concat(out)
end

return M
