-- Daemon swaps and updates, as the UI shows them. The daemon decides and
-- runs all of it and tells the clients through events (`daemon.swap.*`,
-- `update.*`); this module only draws them:
--
-- - the parked `selfdev_reload` call: what the swap waits for, the switch,
--   the reconnect, the outcome;
-- - the status segments `swap` (`update staged`, `switching to 1412`,
--   `reconnecting…`) and `selfdev`;
-- - a notice for an available update and for how a swap ended.
--
-- Replace the module (a file `lua/rb/ui/update.lua` in the config dir) to
-- draw them another way, or turn the component off with
-- `rb.opt.update_ui = { enabled = false }`.

local M = {}

M.defaults = {
  segments = { "swap", "selfdev" },
}

-- The latest event of each kind, as the handlers heard them.
local heard = {
  swap = nil,
  reconnecting = nil,
}

local function invalidate()
  local ok, transcript = pcall(require, "rb.ui.panels.transcript")
  if ok and type(transcript) == "table" and transcript.invalidate_presentation then
    transcript.invalidate_presentation()
  end
end

-- `12345` as `1412`, a build string as its sequence when it has one:
-- `0.1.0-main.1412+b077d665` reads `1412`.
function M.short_build(build)
  if type(build) ~= "string" or build == "" then
    return "the new build"
  end
  local sequence = build:match("%-[%w_]+%.(%d+)%+")
  return sequence or build
end

local function plural(n, one, many)
  return n == 1 and one or many
end

-- One wait item as a line: `turn  fix the build (2m)`.
function M.wait_line(item, now)
  local kind = type(item.kind) == "string" and item.kind or "work"
  local title = type(item.title) == "string" and item.title or ""
  local since = tonumber(item.since)
  local age = ""
  if since and now and now >= since then
    local seconds = now - since
    if seconds >= 3600 then
      age = string.format(" (%dh)", seconds // 3600)
    elseif seconds >= 60 then
      age = string.format(" (%dm)", seconds // 60)
    else
      age = string.format(" (%ds)", seconds)
    end
  end
  local pid = item.pid and (" pid " .. tostring(item.pid)) or ""
  local id = type(item.id) == "string" and (" [" .. item.id .. "]") or ""
  return string.format("%-7s %s%s%s%s", kind, title, id, pid, age)
end

-- What a swap event says in one line.
function M.describe(event)
  if type(event) ~= "table" then
    return nil
  end
  local kind = event.kind
  if kind == "requested" then
    return "swap requested: " .. M.short_build(event.from_build) .. " → " .. M.short_build(event.to_build)
  elseif kind == "waiting" then
    local count = type(event.wait) == "table" and #event.wait or 0
    return string.format(
      "waiting for %d %s (%ds)",
      count,
      plural(count, "piece of work", "pieces of work"),
      (tonumber(event.elapsed_ms) or 0) // 1000
    )
  elseif kind == "switching" then
    return "switching to " .. M.short_build(event.to_build)
  elseif kind == "committed" then
    return "now running " .. M.short_build(event.to_build)
  elseif kind == "rolled_back" then
    return "rolled back in the " .. tostring(event.phase) .. " phase: " .. tostring(event.reason)
  elseif kind == "cancelled" then
    return "cancelled: " .. tostring(event.reason)
  end
  return nil
end

local function line(text, style)
  return { kind = "line", spans = { { text = text, style = style or "ui.tool.notice" } } }
end

-- The parked `selfdev_reload` call's block. `display` is the call's result
-- display (`phase` parked, complete or error), `output` its text. The
-- transcript calls it for the call and redraws it when a swap event comes.
function M.reload_card(display, output)
  local phase = display.phase
  local rows = {}
  if phase == "parked" or phase == "pending" then
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = "rb · ", style = "ui.tool.notice" },
        { text = "Reloading the daemon…", style = "ui.tool.notice" },
      },
    }
    local swap = heard.swap
    if heard.reconnecting then
      rows[#rows + 1] = line("  reconnecting to " .. M.short_build(heard.reconnecting) .. "…")
    elseif type(swap) == "table" and (display.generation == nil or swap.generation == display.generation) then
      local summary = M.describe(swap)
      if summary then
        rows[#rows + 1] = line("  " .. summary)
      end
      if swap.kind == "waiting" and type(swap.wait) == "table" then
        local now = (os and os.time) and os.time() or nil
        for i, item in ipairs(swap.wait) do
          if i > 6 then
            rows[#rows + 1] = line(string.format("    … %d more", #swap.wait - 6), "body.dim")
            break
          end
          rows[#rows + 1] = line("    " .. M.wait_line(item, now), "body.dim")
        end
        rows[#rows + 1] = line("  /swap cancel stops waiting", "body.dim")
      end
    end
    return { kind = "vstack", children = rows }
  end
  local failed = phase == "error"
  if not failed and phase ~= "complete" then
    return nil
  end
  rows[#rows + 1] = {
    kind = "line",
    spans = {
      { text = "rb · ", style = "ui.tool.notice" },
      {
        text = failed and "Reload failed" or "Daemon reloaded",
        style = failed and "ui.tool.output.err" or "ui.tool.glyph.ok",
      },
    },
  }
  if type(output) == "string" and output ~= "" then
    for text in output:gmatch("[^\n]+") do
      rows[#rows + 1] = line(text)
    end
  end
  return { kind = "vstack", children = rows }
end

-- The status line: the reconnect banner first, then the swap, then what the
-- update check found.
function M.swap_segment(state)
  local daemon = type(state) == "table" and state.daemon or nil
  if type(daemon) ~= "table" then
    return nil
  end
  if type(daemon.restarting) == "string" then
    return { text = "reconnecting to " .. M.short_build(daemon.restarting) .. "…", style = "status.warn" }
  end
  local swap = daemon.swap
  if type(swap) == "table" then
    if swap.kind == "waiting" then
      local count = type(swap.wait) == "table" and #swap.wait or 0
      return { text = string.format("swap waits for %d", count), style = "status.warn" }
    elseif swap.kind == "switching" then
      return { text = "switching to " .. M.short_build(swap.to_build), style = "status.warn" }
    elseif swap.kind == "requested" then
      return { text = "swap requested", style = "status.warn" }
    end
  end
  local update = daemon.update
  if type(update) == "table" then
    if update.kind == "staged" then
      return { text = "update staged", style = "body.dim" }
    elseif update.kind == "available" then
      return { text = "update " .. M.short_build(update.version), style = "body.dim" }
    end
  end
  return nil
end

function M.selfdev_segment(state)
  local status = type(state) == "table" and state.status or nil
  if type(status) == "table" and status.self_dev then
    return { text = "self-dev", style = "status.warn" }
  end
  return nil
end

rb.ui.statusline.segment("swap", { render = M.swap_segment })
rb.ui.statusline.segment("selfdev", { render = M.selfdev_segment })

-- A successful handshake established compatibility. Keep the status
-- line free and leave the user's draft alone while the notice has focus.
rb.ui.on("daemon.build_changed", function(ctx)
  local id
  id = rb.ui.win.open({
    title = "Server build changed", width = 56, height = 5,
    footer = " Esc, Enter or click to dismiss ",
    keys = { ["<Enter>"] = "close" },
    on_click = function() rb.ui.win.close(id) end,
    render = function()
      return { kind = "vstack", children = {
        line(" Connected. Your session is ready."),
        line(" Server " .. M.short_build(ctx.daemon) .. "  ·  Client " .. M.short_build(ctx.client), "body.dim"),
        line(" These builds are compatible. See /status for details.", "body.dim"),
      } }
    end,
  })
end)

-- What the handlers keep, and the notices.
local function on_swap(ctx)
  heard.swap = ctx
  if ctx.kind == "committed" or ctx.kind == "rolled_back" or ctx.kind == "cancelled" then
    heard.reconnecting = nil
  end
  invalidate()
end

for _, name in ipairs({
  "daemon.swap.requested",
  "daemon.swap.waiting",
  "daemon.swap.switching",
}) do
  rb.ui.on(name, on_swap)
end

rb.ui.on("daemon.swap.committed", function(ctx)
  on_swap(ctx)
  rb.ui.notify({ text = "The daemon now runs " .. M.short_build(ctx.to_build) .. ".", level = "info" })
end)

rb.ui.on("daemon.swap.rolled_back", function(ctx)
  on_swap(ctx)
  rb.ui.notify({ text = "The daemon swap " .. M.describe(ctx) .. ".", level = "warn" })
end)

rb.ui.on("daemon.swap.cancelled", function(ctx)
  on_swap(ctx)
  rb.ui.notify({ text = "The daemon swap was cancelled: " .. tostring(ctx.reason), level = "info" })
end)

rb.ui.on("server.event", function(ctx)
  local payload = ctx.payload or {}
  heard.reconnecting = payload.to_build or "the new build"
  invalidate()
end, { types = { "Restarting" } })

rb.ui.on("session.opened", function()
  if heard.reconnecting then
    heard.reconnecting = nil
    invalidate()
  end
end)

rb.ui.on("update.available", function(ctx)
  rb.ui.notify({
    text = "rustbucket " .. tostring(ctx.version) .. " is available: `rustbucket update` installs it.",
    level = "info",
  })
end)

rb.ui.on("update.staged", function(ctx)
  rb.ui.notify({
    text = "rustbucket " .. tostring(ctx.version) .. " is downloaded and verified: `rustbucket update` installs it.",
    level = "info",
  })
end)

rb.ui.on("update.installed", function(ctx)
  rb.ui.notify({
    text = "rustbucket " .. tostring(ctx.version) .. " is installed. The daemon moves to it when it is idle.",
    level = "info",
  })
end)

-- For tests: what the handlers heard.
function M.heard()
  return heard
end

return M
