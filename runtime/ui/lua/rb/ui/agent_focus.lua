-- Display-only fallback for older tool calls and events without a focus.
local M = {}

local function shorten(text, fallback)
  if type(text) ~= "string" then return nil end
  local first = text:match("^[^\r\n]*") or ""
  local words = {}
  for word in first:gmatch("%S+") do
    -- Titles and tasks are both untrusted display text.
    if word:find("[=/\\@:]" ) or (utf8.len(word) or math.huge) > 24 then break end
    if word:find("%c") then break end
    local unsafe = false
    for _, cp in utf8.codes(word) do
      if (cp >= 0x200b and cp <= 0x200f) or (cp >= 0x202a and cp <= 0x202e)
        or (cp >= 0x2066 and cp <= 0x2069) then unsafe = true; break end
    end
    if unsafe then break end
    words[#words + 1] = word
    if #words >= (fallback and 8 or 16) then break end
  end
  local joined = table.concat(words, " ")
  local end_byte = utf8.offset(joined, 65)
  joined = (end_byte and joined:sub(1, end_byte - 1) or joined):gsub("%s+$", "")
  if joined ~= "" then return joined end
end

function M.name(focus, task)
  return shorten(focus, false) or shorten(task, true) or "Agent task"
end
return M
