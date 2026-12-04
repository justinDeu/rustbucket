-- Text a card shows that it did not write: a command, a path, an argument,
-- a question's words. The Unicode bidirectional controls (U+202A-U+202E,
-- U+2066-U+2069) reorder what is drawn around them, so a name can read as
-- another one ("evil\u{202E}gnp.sh" reads as "evilsh.png"). The terminal
-- would draw them as nothing; the card shows each as its code point, in
-- place, so what is on the card is what is in the text.

local function show(mark)
  return string.format("‹U+%04X›", utf8.codepoint(mark))
end

---@param text any
---@return string
return function(text)
  if type(text) ~= "string" then
    return text
  end
  -- U+202A-U+202E are E2 80 AA-AE, U+2066-U+2069 are E2 81 A6-A9.
  if not text:find("\xE2", 1, true) then
    return text
  end
  text = text:gsub("\xE2\x80[\xAA-\xAE]", show)
  text = text:gsub("\xE2\x81[\xA6-\xA9]", show)
  return text
end
