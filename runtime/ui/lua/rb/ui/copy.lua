-- /copy: the last assistant reply and its fenced code blocks, to the
-- clipboard. The list offers the whole reply first, then every block in
-- order, labeled with its number, its language, its first line and its line
-- count; the preview under the list shows the item as it will be copied.
-- Enter copies and closes with a short notice, and `/copy <n>` copies the
-- n-th block with no window at all. The reply and block walk mirror the
-- `<C-y>` path in Rust (crates/rb-tui/src/clipboard.rs), so both pick the
-- same text.

local M = {}

-- The lines of `text`, as Rust's `str::lines` makes them: split on newlines,
-- with no empty last line for one trailing newline.
local function lines_of(text)
  if text == nil or text == "" then
    return {}
  end
  local out = {}
  for line in tostring(text):gmatch("([^\n]*)\n?") do
    out[#out + 1] = line
  end
  return out
end

local function count_text(n)
  return n .. " line" .. (n == 1 and "" or "s")
end

---The text of the last assistant message of `state`'s transcript: its text
---blocks joined by a newline, nil when the newest reply holds no text. An
---earlier reply is not fallen back to, as the `<C-y>` path does not either.
---@param state table?
---@return string?
function M.reply(state)
  local transcript = type(state) == "table" and state.transcript or nil
  local messages = type(transcript) == "table" and transcript.messages or nil
  if type(messages) ~= "table" then
    return nil
  end
  for i = #messages, 1, -1 do
    local message = messages[i]
    if type(message) == "table" and message.role == "Assistant" then
      local parts = {}
      local content = type(message.content) == "table" and message.content or {}
      for _, block in ipairs(content) do
        if type(block) == "table" and block.type == "text" and type(block.text) == "string" then
          parts[#parts + 1] = block.text
        end
      end
      local text = table.concat(parts, "\n")
      return text ~= "" and text or nil
    end
  end
  return nil
end

---The fenced code blocks of `text`, in order: `{ lang, code }` each, the
---language empty when the fence names none. A fence no line closes still
---yields the lines it started. Mirrors `extract_code_blocks` in rb-tui's
---clipboard.rs.
---@param text string
---@return { lang: string, code: string }[]
function M.blocks(text)
  local blocks, open, lang, code = {}, false, "", {}
  for _, line in ipairs(lines_of(text)) do
    local trimmed = line:match("^%s*(.-)%s*$")
    local fence = trimmed:sub(1, 3) == "```"
    if fence and not open then
      open, lang, code = true, trimmed:sub(4):match("^%s*(.-)%s*$"), {}
    elseif fence and open then
      open = false
      blocks[#blocks + 1] = { lang = lang, code = table.concat(code, "\n") }
      lang, code = "", {}
    elseif open then
      code[#code + 1] = line
    end
  end
  if open and #code > 0 then
    blocks[#blocks + 1] = { lang = lang, code = table.concat(code, "\n") }
  end
  return blocks
end

---The picker's items: the whole reply, then each of its code blocks. Empty
---when there is no reply.
---@param reply string?
---@return table[]
function M.items(reply)
  local items = {}
  if reply == nil then
    return items
  end
  items[#items + 1] = {
    id = "reply",
    text = "Whole reply",
    hint = count_text(#lines_of(reply)),
    value = reply,
  }
  for i, block in ipairs(M.blocks(reply)) do
    local first = (lines_of(block.code)[1] or ""):match("^%s*(.-)%s*$")
    items[#items + 1] = {
      id = tostring(i),
      text = i .. ". " .. (block.lang ~= "" and block.lang or "code"),
      detail = first ~= "" and first or nil,
      hint = count_text(#lines_of(block.code)),
      value = block.code,
      lang = block.lang,
      index = i,
    }
  end
  return items
end

-- What the notice names the item: "reply", "rust block 2", "block 3".
local function name_of(item)
  if item.index == nil then
    return "reply"
  end
  return (item.lang ~= nil and item.lang ~= "" and item.lang .. " " or "") .. "block " .. item.index
end

---Copy `text` to the clipboard and say what went, or warn when no way
---worked.
---@param text string
---@param item table The list item the text came from.
function M.copy(text, item)
  if rb.ui.clipboard.copy(text) then
    rb.ui.notify({ text = "Copied " .. name_of(item) .. " (" .. count_text(#lines_of(text)) .. ")" })
  else
    rb.ui.notify({ text = "copy failed", level = "warn" })
  end
end

-- The markdown the preview shows: the reply as it came, a block fenced with
-- its language so it is colored as code.
local function preview_text(item)
  if item == nil then
    return ""
  end
  if item.index == nil then
    return item.value
  end
  return "```" .. (item.lang or "") .. "\n" .. item.value .. "\n```"
end

-- The window that is open, so a second /copy brings it forward.
local open_win

---Open the picker over the last reply, or bring the open one forward. The
---window renders when a key is taken and when a message arrives, never per
---frame.
---@return rb.ui.kit.Win
function M.open()
  local kit = rb.ui.kit
  if open_win and open_win:is_mounted() then
    open_win:focus()
    return open_win
  end
  local list = kit.List.new({ empty = "No reply to copy yet" })
  local preview = kit.Markdown.new({ empty = "nothing to preview" })
  local layout = kit.layout.col({
    { name = "list", child = list, size = 2 },
    {
      name = "preview",
      child = preview,
      size = { grow = 1 },
      border = "rounded",
      title = "preview",
      padding = { 0, 1 },
    },
  })
  local win
  list:on("submit", function(_, item)
    if item ~= nil then
      win:close()
      M.copy(item.value, item)
    end
  end)
  win = kit.Win.new({
    name = "copy",
    style = "float",
    title = "copy",
    redraw = "manual",
    child = layout,
    keys = { ["<CR>"] = { "submit", desc = "copy" } },
    render = function(_, ctx)
      local area = ctx.area or {}
      local height = math.max(6, math.tointeger(area.height) or 16)
      local reply = M.reply(ctx.state)
      list:set_items(M.items(reply))
      local item = list:selected()
      preview:set_text(preview_text(item))
      layout.boxes[1].size = math.max(1, math.min(#list:items(), math.max(2, height // 2)))
      layout.boxes[2].title = item ~= nil and item.text or "preview"
      return layout
    end,
  })
  -- A message, a rewind or a fork changes what the last reply is.
  local events = rb.ui.on("server.event", function()
    win:redraw()
  end, { types = { "MessageAdded", "SessionRewound", "SessionForked", "AttachAccepted" } })
  win:on("close", function()
    events:remove()
    if open_win == win then
      open_win = nil
    end
  end)
  open_win = win
  return win:mount()
end

---The command body: `/copy` opens the picker, `/copy <n>` copies the n-th
---block of the last reply at once. Every dead end is a notice.
---@param ctx table
function M.run(ctx)
  local reply = M.reply(ctx and ctx.state)
  if reply == nil then
    rb.ui.notify({ text = "No reply to copy yet", level = "warn" })
    return nil
  end
  local arg = ctx and ctx.args and ctx.args[1]
  if arg == nil or arg == "" then
    M.open()
    return nil
  end
  local n = tonumber(arg)
  if n == nil or n < 1 or n ~= math.floor(n) then
    rb.ui.notify({ text = "Not a block number: " .. arg, level = "warn" })
    return nil
  end
  n = math.floor(n)
  local blocks = M.blocks(reply)
  local block = blocks[n]
  if block == nil then
    local what = #blocks == 0 and "The last reply has no code blocks"
      or ("No block " .. n .. " (the reply has " .. #blocks .. ")")
    rb.ui.notify({ text = what, level = "warn" })
    return nil
  end
  M.copy(block.code, { lang = block.lang, index = n })
  return nil
end

return M
