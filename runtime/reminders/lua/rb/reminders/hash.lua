-- A short name for a path, for the key of a note. FNV-1a over the bytes, 64
-- bits, as 16 hex digits. It names a note, it protects nothing.

local M = {}

function M.of(text)
  local h = 0xcbf29ce484222325
  for i = 1, #text do
    h = (h ~ text:byte(i)) * 0x100000001b3
  end
  return string.format("%016x", h)
end

return M
