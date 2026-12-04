local M = {}

---Remove white space from both ends of a string.
---@param s string
---@return string
function M.trim(s)
  return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

---Whether a string is empty or holds only white space. `nil` counts as empty.
---@param s string|nil
---@return boolean
function M.is_blank(s)
  return tostring(s or ""):match("^%s*$") ~= nil
end

---The text up to the first line feed.
---@param text any Converted with tostring.
---@return string
function M.first_line(text)
  return (tostring(text):match("^[^\n]*"))
end

---Split text at line feeds and keep the empty lines. A final line feed starts one more empty line.
---@param text string
---@return string[]
function M.split_lines(text)
  local lines = {}
  for line in (text .. "\n"):gmatch("(.-)\n") do
    lines[#lines + 1] = line
  end
  return lines
end

---Cut a string to `max` codepoints and end it in an ellipsis when it was cut. Text that is not valid UTF-8 comes back whole.
---@param s any Converted with tostring.
---@param max integer
---@param ellipsis? string Default "…".
---@return string
function M.truncate_chars(s, max, ellipsis)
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
  return table.concat(out) .. (ellipsis or "…")
end

return M
