-- Deterministic slicing without changing the host watchdog.
generation_test = { label = "OLD", lines = 1, step = 0, clock = 0 }
local t = generation_test
rb.ui.monotonic_ms = function()
  t.clock = t.clock + t.step
  return t.clock
end
function t.card(call)
  local rows = {}
  for i = 1, t.lines do
    rows[i] = { kind = "text", text = t.label .. ":" .. call.id .. ":" .. i }
  end
  return { kind = "vstack", children = rows }
end
-- The card of a `custom` call, as a `tool.call` hook of the tool surface.
function t.tool()
  rb.ui.hook.set("tool.call", t.card, { key = "custom" })
end
function t.native()
  rb.ui.renderer.replace("content.tool_use", { render = t.card })
end
-- The hook reads globals, which its vm does not stand for: re-set it, so
-- the hook generation moves and the cached cards with it.
function t.invalidate()
  t.tool()
  require("rb.ui.panels.transcript").invalidate_presentation()
end
t.tool()
