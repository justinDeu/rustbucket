-- The answer of a slash command: a dim echo of what was typed, then the
-- result under a `└` gutter.
--
--   › /permissions
--   └ ✓ Rules reloaded
--       allow   shell(git *)       init.lua
--       deny    shell(rm -rf *)    init.lua
--     Sources
--       init.lua  2 rules
--
-- The block is a `command_notice`: command?, title?, status?, lines?, table?
-- (rows of key, desc, current?) and sections? (title, lines?, table?). A
-- command returns `{ kind = "notice", ... }` with those fields and the
-- client puts the block in the transcript.

local GLYPH = { ok = "✓", warn = "!", err = "✗", info = "•" }
local STATUS_STYLE = {
  ok = "command.ok",
  warn = "command.warn",
  err = "command.err",
  info = "command.key",
}

local KEY_MAX = 28

local function text_width(text)
  return rb.ui.text.width(tostring(text or ""))
end

local function pad(text, width)
  return text .. string.rep(" ", math.max(0, width - text_width(text)))
end

local function truncate(text, width)
  if text_width(text) <= width then
    return text
  end
  local out, used = {}, 0
  for _, code in utf8.codes(text) do
    local ch = utf8.char(code)
    local w = text_width(ch)
    if used + w > width - 1 then
      break
    end
    out[#out + 1] = ch
    used = used + w
  end
  return table.concat(out) .. "…"
end

-- Rows collect as { spans, hang }: the spans of one logical row and the
-- column a wrapped continuation starts at.
local function push_table(rows, lead, entries)
  local key_width = 0
  for _, entry in ipairs(entries) do
    key_width = math.max(key_width, text_width(entry.key))
  end
  key_width = math.min(key_width, KEY_MAX)
  for _, entry in ipairs(entries) do
    local mark = entry.current and "● " or "  "
    local spans = {
      { text = lead, style = "command.desc" },
      { text = mark, style = entry.current and "command.ok" or "command.desc" },
      { text = pad(truncate(entry.key, key_width), key_width), style = "command.key" },
    }
    local desc = tostring(entry.desc or "")
    if desc ~= "" then
      spans[#spans + 1] = { text = "  " .. desc, style = "command.desc" }
    end
    rows[#rows + 1] = { spans = spans, hang = text_width(lead) + 2 + key_width + 2 }
  end
end

local function push_lines(rows, lead, lines)
  for _, line in ipairs(lines or {}) do
    rows[#rows + 1] = {
      spans = { { text = lead .. tostring(line), style = "command.desc" } },
      hang = text_width(lead),
    }
  end
end

rb.ui.renderer.register("content.command_notice", {
  label = "Command result",
  render = function(block, ctx)
    local width = math.max(20, (type(ctx) == "table" and tonumber(ctx.width)) or 80)
    local rows = {}
    local first = true
    -- The first row of the result carries the gutter, the rest are
    -- indented under it.
    local function gutter()
      if first then
        first = false
        return "└ "
      end
      return "  "
    end
    local function add(row)
      table.insert(row.spans, 1, { text = gutter(), style = "command.echo" })
      row.hang = row.hang + 2
      rows[#rows + 1] = row
    end
    local function add_all(list)
      for _, row in ipairs(list) do
        add(row)
      end
    end

    local status = block.status
    local glyph = status and GLYPH[status]
    if block.title or glyph then
      local spans = {}
      if glyph then
        spans[#spans + 1] = { text = glyph .. " ", style = STATUS_STYLE[status] }
      end
      spans[#spans + 1] = { text = tostring(block.title or ""), style = "command.heading" }
      add({ spans = spans, hang = glyph and 2 or 0 })
    end

    local body = {}
    push_lines(body, glyph and "  " or "", block.lines)
    push_table(body, glyph and "  " or "", block.table or {})
    add_all(body)

    for _, section in ipairs(block.sections or {}) do
      add({
        spans = { { text = tostring(section.title or ""), style = "command.heading" } },
        hang = 0,
      })
      local part = {}
      push_lines(part, "  ", section.lines)
      push_table(part, "  ", section.table or {})
      add_all(part)
    end

    local children = {}
    if block.command and block.command ~= "" then
      children[#children + 1] = {
        kind = "line",
        spans = { { text = "› " .. block.command, style = "command.echo" } },
      }
    end
    if first then
      -- Nothing but the echo: say so under the gutter.
      children[#children + 1] = {
        kind = "line",
        spans = {
          { text = "└ ", style = "command.echo" },
          { text = "done", style = "command.echo" },
        },
      }
    end
    for _, row in ipairs(rows) do
      local wrapped = rb.ui.text.wrap(row.spans, width, { hang = row.hang })
      for _, spans in ipairs(wrapped) do
        children[#children + 1] = { kind = "line", spans = spans }
      end
    end
    return { kind = "vstack", children = children }
  end,
})
