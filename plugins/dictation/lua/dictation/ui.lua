-- Native dictation (speech-to-text): the /dictation command + statusline
-- indicator.
--
-- Config is Lua code via rb.dictation.setup{} (registered from Rust). The
-- default toggle key is a `keys` entry of plugin.json, so a spec's `keys`
-- replaces it and `keys = false` drops it. This file wires the command and
-- the statusline segment that reads state.dictation (populated each frame by
-- the runtime).
--
-- Trigger is configurable via rb.dictation.setup{ ... }:
--   mode = "hold"   -- (default) push-to-talk: hold a key to record, release to
--                   --   send. Detected from the key-repeat stream, so it works
--                   --   in any terminal/tmux. Set hold_key (default "space"),
--                   --   tap_threshold_ms (silence gap, default 200), and
--                   --   hold_requires_empty_input (default true).
--   mode = "toggle" -- tap the bound key to start, tap again to send.

-- /dictation: runtime switches and the bootstrap helpers. Everything it does is
-- a `rb.dictation.*` host call or a UI action, so a user can rename it, add a
-- subcommand or take it away with `rb.ui.command.replace` / `disable`.
local SUBCOMMANDS = { "on", "off", "setup", "doctor", "model", "refine", "toggle" }
local USAGE = "on|off|setup|doctor|model <name>|refine on|off"

-- Keep instructions and diagnostic output available for copy. Local
-- switches only need a short confirmation, like a theme change.
local function notice(text)
  return { kind = "notice", text = text }
end

local function confirm(text)
  rb.ui.notify({ text = text })
end

local function dictation(ctx)
  local args = ctx.args or {}
  local sub, value = args[1] or "", args[2]
  -- A headless UI has no microphone; the commands say so and change nothing.
  if not rb.dictation.available() then
    return notice("dictation commands are unavailable in an isolated UI")
  end
  if sub == "" or sub == "toggle" then
    return { kind = "ui_action", action = "dictation.toggle" }
  elseif sub == "on" then
    rb.dictation.enable()
    return confirm("dictation enabled")
  elseif sub == "off" then
    rb.dictation.disable()
    -- Aborts a recording in flight.
    rb.ui.action.run("dictation.cancel")
    return confirm("dictation disabled")
  elseif sub == "setup" then
    return notice(rb.dictation.install_help())
  elseif sub == "doctor" then
    return notice(rb.dictation.doctor())
  elseif sub == "model" then
    rb.dictation.set_model(value)
    if value then
      return confirm("dictation STT model set to " .. value)
    end
    return confirm("dictation STT model override cleared (using config/env)")
  elseif sub == "refine" then
    if value == "on" then
      rb.dictation.refine_enable()
      return confirm("dictation refine enabled")
    elseif value == "off" then
      rb.dictation.refine_disable()
      return confirm("dictation refine disabled")
    end
    return notice("usage: /dictation refine on|off")
  end
  return notice(string.format("unknown /dictation subcommand: %q (%s)", sub, USAGE))
end

rb.ui.command.register("dictation", {
  group = "Tools",
  aliases = { "dict", "dictate" },
  description = "Native speech-to-text dictation",
  arg_hint = "[" .. USAGE .. "]",
  palette = true,
  -- Dictation is local: it never touches the turn.
  during_turn = "run",
  args = {
    {
      name = "subcommand",
      type = "string",
      description = "on|off|setup|doctor|model|refine|toggle",
      complete = SUBCOMMANDS,
    },
    { name = "value", type = "string", description = "model name, or `on`/`off` for refine" },
  },
  run = dictation,
})

-- Statusline indicator. Hidden when dictation is disabled. While a pipeline
-- phase is active, shows an animated spinner + the phase; otherwise a quiet
-- mark so the user can see dictation is armed.
rb.ui.statusline.segment("dictation", {
  render = function(state)
    local d = state.dictation
    if not d or not d.enabled then
      return nil
    end

    local phase = d.phase or "idle"
    local spinner = d.spinner or ""

    if phase == "recording" then
      -- Loud, animated "● REC" so it's unmissable while the mic is live.
      return { text = spinner .. " ● REC", style = "status.err" }
    elseif phase == "transcribing" then
      return { text = spinner .. " transcribing…", style = "status.warn" }
    elseif phase == "refining" then
      return { text = spinner .. " refining…", style = "status.warn" }
    elseif phase == "error" then
      local msg = d.error or "dictation error"
      return { text = "✗ " .. msg, style = "status.err" }
    end

    -- Idle: a quiet mark that dictation is armed. The engine and model are
    -- in `rb.dictation.doctor()`.
    return { text = "🎙", style = "body.dim" }
  end,
})
