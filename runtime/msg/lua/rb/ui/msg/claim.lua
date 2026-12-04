-- The claim on the host's notices (`rb.ui.msg_claim`): what the host would
-- show as a native toast reaches the message layer instead, as a message.
-- This module is what the component's UI half sets up.
--
-- The notice arrives as `{ text, level, kind, source, timeout_ms, node?,
-- desktop? }`:
--
--   kind "command"  a command's structured answer, `node` its block: it
--                  enters as kind `command`, which the shipped routes put
--                  in the transcript
--   kind "echo"     words the transcript shows already: it enters as kind
--                  `echo`, which the shipped routes keep in the history
--                  and show nowhere
--   otherwise       daemon notices (kind `daemon`, source "daemon"), failed
--                  callbacks (kind `error`) and `rb.ui.notify` calls (kind
--                  `notify`) enter as themselves
--
-- A `rb.ui.notify` call is one message per level and text (its id is made
-- of them), so the same words again keep the one message up — the rule the
-- native toast held.
--
-- `rb.opt.ui.messages.enabled = false` hands the notices back: the claim is
-- released and the host's own fallbacks stand again, from the notice that
-- found the layer off. Set it in a file that runs before the plugins load
-- (`init.lua`) to keep the native toast from the first notice.

local M = {}

local handle

local function layer_enabled()
  -- The option may sit behind a typed accessor: read the field, whatever
  -- carries it.
  local opt = rb.opt.ui.messages
  return opt == nil or opt.enabled ~= false
end

-- The message a notice becomes.
local function message_of(ctx)
  if ctx.kind == "command" then
    return {
      text = type(ctx.text) == "string" and ctx.text ~= "" and ctx.text or nil,
      node = ctx.node,
      kind = "command",
      level = ctx.level,
      source = ctx.source,
    }
  end
  if ctx.kind == "echo" then
    return { text = ctx.text, kind = "echo", level = ctx.level, source = ctx.source }
  end
  local msg = {
    id = ctx.kind == "notify" and ("notify:" .. tostring(ctx.level) .. ":" .. tostring(ctx.text)) or nil,
    text = ctx.text,
    kind = ctx.kind,
    level = ctx.level,
    source = ctx.source,
    timeout_ms = type(ctx.timeout_ms) == "number" and ctx.timeout_ms or nil,
  }
  if ctx.desktop == true then
    msg.desktop = true
  end
  return msg
end

---The handler the claim stands on: a host notice becomes a message. What
---`rb.ui.msg_claim` was given, so the specs and a replaced UI half can run
---it with a notice of their own.
---@param ctx table
function M.claim(ctx)
  if not layer_enabled() then
    -- Give the claim back and say the notice the way a UI with no msg
    -- layer does: the native toast, and the transcript for a command's
    -- answer. An echo the host shows nowhere as it is.
    M.remove()
    if ctx.kind == "command" and type(ctx.node) == "table" then
      rb.ui.transcript.report(ctx.node)
    elseif ctx.kind ~= "echo" and type(ctx.text) == "string" and ctx.text:match("%S") then
      local notice = { text = ctx.text, level = ctx.level }
      if type(ctx.timeout_ms) == "number" then
        notice.timeout_ms = ctx.timeout_ms
      end
      if ctx.desktop == true then
        notice.desktop = true
      end
      rb.ui.notify(notice)
    end
    return
  end
  require("rb.ui.msg").emit(message_of(ctx))
end

---Take the claim, if none stands. Called by the component's UI half.
function M.setup()
  if handle ~= nil then
    return
  end
  handle = rb.ui.msg_claim(M.claim)
end

---Give the claim back. The host's notices draw as they did before it stood.
function M.remove()
  if handle ~= nil then
    handle:remove()
    handle = nil
  end
end

return M
