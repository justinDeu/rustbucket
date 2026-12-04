-- The desktop view: the message is for the terminal notification (OSC 777,
-- OSC 9 or the bell, by the notify plugin's `terminal` option), not for the
-- screen. `show` raises it and draws nothing.
--
-- A message that asked for the notification itself (`desktop = true`, which
-- the core honors at emit, whatever view shows it) is not told twice.

local M = {}

---Raise the terminal notification for the message.
function M.show(msg)
  if msg.desktop == true then
    return
  end
  local body = type(msg.text) == "string" and msg.text ~= "" and msg.text
    or (type(msg.title) == "string" and msg.title or "")
  if body ~= "" then
    local opts
    if type(msg.title) == "string" and msg.title ~= "" then
      opts = { title = msg.title }
    end
    rb.ui.desktop_notify(body, opts)
  end
end

function M.update() end

function M.dismiss() end

return M
