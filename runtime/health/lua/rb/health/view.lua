-- The `/health` view: a tabbed kit window over the report the session half
-- built, plus the checks of the UI's own VM and the UI's diagnostics.
--
-- Tabs: Overview (the counts, every problem, every section), then the
-- sections by area. Problems come first in each tab, and a tab with problems
-- carries their count. The window renders once per key or resize
-- (`redraw = "manual"`): the rows are wrapped once per width.
local report = require("rb.health.report")
local core = require("rb.health.core")

local M = {}

local GLYPH = { ok = "✓", info = "•", warn = "▲", error = "✗" }
local STYLE = { ok = "ui.ok", info = "ui.info", warn = "ui.warn", error = "ui.err" }
local RANK = { error = 1, warn = 2, info = 3, ok = 4 }
local BADGE = { ok = "ok", info = "info", warn = "warn", error = "err" }

---The tabs of the view, in order, and the sections each takes. A section of
---a plugin's own check goes under Plugins; a core section no tab names goes
---under Config.
M.TABS = {
  { id = "overview", label = "Overview" },
  { id = "config", label = "Config", sections = { "config", "project trust" } },
  {
    id = "plugins",
    label = "Plugins",
    sections = { "plugins", "plugin options (session)", "wrong-vm calls (session)" },
  },
  { id = "providers", label = "Providers", sections = { "providers" } },
  { id = "ui", label = "UI", sections = { "UI diagnostics", "Diagrams", "wrong-vm calls (ui)", "plugin options (ui)" } },
  { id = "types", label = "Types", sections = { "type stubs" } },
}

---The UI's diagnostics (`rb.ui.diagnostics()`): callbacks that
---failed, names another owner took, keymaps without a way out.
---@param h table
function M.ui_diagnostics(h)
  h.start("UI diagnostics")
  local list = rb.ui.diagnostics()
  if #list == 0 then
    h.ok("no UI diagnostics")
    return
  end
  for _, d in ipairs(list) do
    local msg = d.message
    if d.source and d.source ~= "" then
      msg = msg .. " (" .. d.source .. ")"
    end
    if d.severity == "error" then
      h.error(msg)
    elseif d.severity == "warning" then
      h.warn(msg)
    else
      h.info(msg)
    end
  end
end

---The checks of the UI VM, as sections to append to the session's report.
---`plugins` is what the session half sent: name, enabled, declares_config, halves.
---@param plugins table[]
---@return rb.health.Section[]
function M.ui_sections(plugins)
  local rep = report.new()
  local h = report.writer(rep, "ui")
  M.ui_diagnostics(h)
  h.start("Diagrams")
  for _, item in ipairs(rb.ui.markdown.diagram_health()) do h.info(item) end
  core.inert(h, "ui")
  core.setups(h, plugins or {}, "ui", "ui")
  return rep.sections
end

---The session's report with the UI's sections after it. `name` is the filter
---that was asked for: the UI sections are part of the core run.
---@param reply table
---@param name string?
---@return rb.health.Report
function M.combine(reply, name)
  local rep = { sections = {} }
  for _, section in ipairs(reply.report and reply.report.sections or {}) do
    rep.sections[#rep.sections + 1] = section
  end
  if name == nil or name == "" or name == "core" then
    for _, section in ipairs(M.ui_sections(reply.plugins)) do
      section.source = "ui"
      rep.sections[#rep.sections + 1] = section
    end
  end
  return rep
end

-- The worst level of a section and its count of each level.
local function tally(section)
  local counts = { ok = 0, info = 0, warn = 0, error = 0 }
  local worst = "ok"
  for _, item in ipairs(section.items) do
    counts[item.level] = (counts[item.level] or 0) + 1
    if RANK[item.level] < RANK[worst] then
      worst = item.level
    end
  end
  if #section.items == 0 then
    worst = "info"
  end
  return worst, counts
end

local function plural(n, one, many)
  return n .. " " .. (n == 1 and one or many)
end

-- `1 error · 2 warnings · 3 ok`, the levels that have any.
local function summary(counts)
  local parts = {}
  for _, entry in ipairs({
    { "error", "error", "errors" },
    { "warn", "warning", "warnings" },
    { "info", "info", "info" },
    { "ok", "ok", "ok" },
  }) do
    local n = counts[entry[1]] or 0
    if n > 0 then
      parts[#parts + 1] = plural(n, entry[2], entry[3])
    end
  end
  return table.concat(parts, " · ")
end

---Which tab a section belongs to.
---@param section rb.health.Section
---@return string
function M.tab_of(section)
  for _, tab in ipairs(M.TABS) do
    for _, name in ipairs(tab.sections or {}) do
      if section.name == name then
        return tab.id
      end
    end
  end
  if section.source ~= "core" and section.source ~= "ui" then
    return "plugins"
  end
  return "config"
end

-- The rows of one item: the glyph and the message, its advice under it.
local function item_rows(item, rows, prefix)
  local msg = item.msg
  local first = { kind = "line", hang = 4, spans = {
    { text = "  " .. GLYPH[item.level] .. " ", style = STYLE[item.level] },
  } }
  if prefix then
    first.spans[#first.spans + 1] = { text = prefix .. "  ", style = "ui.muted" }
  end
  first.spans[#first.spans + 1] = { text = msg, style = item.level == "ok" and "ui.kv.value" or nil }
  rows[#rows + 1] = first
  for _, advice in ipairs(item.advice or {}) do
    rows[#rows + 1] = {
      kind = "line",
      hang = 6,
      spans = { { text = "    ↳ ", style = "ui.muted" }, { text = advice, style = "ui.muted" } },
    }
  end
end

-- Problems first: sections by their worst level, items by theirs, the
-- order of the report kept inside a level.
local function by_level(list, level_of)
  local indexed = {}
  for i, value in ipairs(list) do
    indexed[i] = { value = value, i = i, rank = RANK[level_of(value)] }
  end
  table.sort(indexed, function(a, b)
    if a.rank ~= b.rank then
      return a.rank < b.rank
    end
    return a.i < b.i
  end)
  local out = {}
  for i, entry in ipairs(indexed) do
    out[i] = entry.value
  end
  return out
end

local function problem_rank(level)
  return (level == "error" or level == "warn") and level or "ok"
end

---The rows of a tab that lists sections.
---@param sections rb.health.Section[]
---@return table[]
function M.section_rows(sections)
  local rows = {}
  local ordered = by_level(sections, function(section)
    return problem_rank((tally(section)))
  end)
  for i, section in ipairs(ordered) do
    if i > 1 then
      rows[#rows + 1] = ""
    end
    local worst, counts = tally(section)
    rows[#rows + 1] = {
      kind = "line",
      spans = {
        { text = section.name, style = "ui.list.section" },
        { text = "  " .. summary(counts), style = (worst == "error" or worst == "warn") and STYLE[worst] or "ui.muted" },
      },
    }
    local items = by_level(section.items, function(item)
      return problem_rank(item.level)
    end)
    for _, item in ipairs(items) do
      item_rows(item, rows)
    end
    if #section.items == 0 then
      rows[#rows + 1] = { kind = "line", spans = { { text = "    nothing to report", style = "ui.muted" } } }
    end
  end
  if #sections == 0 then
    rows[#rows + 1] = { kind = "line", spans = { { text = "No checks reported here.", style = "ui.muted" } } }
  end
  return rows
end

---The rows of the Overview tab: the counts, every problem with its section,
---then each section with its counts.
---@param rep rb.health.Report
---@return table[]
function M.overview_rows(rep)
  local text = rb.ui.kit.text
  local counts = report.counts(rep)
  local rows = {}
  local badges = { kind = "line", spans = {} }
  for _, entry in ipairs({
    { "error", "error", "errors" },
    { "warn", "warning", "warnings" },
    { "info", "info", "info" },
    { "ok", "ok", "ok" },
  }) do
    local n = counts[entry[1]]
    local badge = text.badge(plural(n, entry[2], entry[3]), n > 0 and BADGE[entry[1]] or "info")
    if n == 0 then
      badge.style = "ui.muted"
    end
    badges.spans[#badges.spans + 1] = badge
    badges.spans[#badges.spans + 1] = { text = " " }
  end
  rows[#rows + 1] = badges
  rows[#rows + 1] = ""
  local problems = {}
  for _, section in ipairs(rep.sections) do
    for _, item in ipairs(section.items) do
      if item.level == "error" or item.level == "warn" then
        problems[#problems + 1] = { item = item, section = section.name }
      end
    end
  end
  problems = by_level(problems, function(p)
    return p.item.level
  end)
  if #problems == 0 then
    rows[#rows + 1] = { kind = "line", spans = {
      { text = "  ✓ ", style = "ui.ok" },
      { text = "No problems found.", style = "ui.kv.value" },
    } }
  else
    rows[#rows + 1] = { kind = "line", spans = { { text = "Problems", style = "ui.list.section" } } }
    for _, p in ipairs(problems) do
      item_rows(p.item, rows, p.section)
    end
  end
  rows[#rows + 1] = ""
  rows[#rows + 1] = { kind = "line", spans = { { text = "Sections", style = "ui.list.section" } } }
  local width = 0
  for _, section in ipairs(rep.sections) do
    width = math.max(width, text.width(section.name))
  end
  for _, section in ipairs(rep.sections) do
    local worst, section_counts = tally(section)
    rows[#rows + 1] = { kind = "line", spans = {
      { text = "  " .. GLYPH[worst] .. " ", style = STYLE[worst] },
      { text = text.pad(section.name, width + 2), style = "ui.kv.value" },
      { text = summary(section_counts), style = "ui.muted" },
    } }
  end
  return rows
end

---The tabs for `rep`: id, label, badge and rows.
---@param rep rb.health.Report
---@return { id: string, label: string, badge: integer?, badge_level: string?, rows: table[] }[]
function M.tabs(rep)
  local by_tab = {}
  for _, section in ipairs(rep.sections) do
    local id = M.tab_of(section)
    by_tab[id] = by_tab[id] or {}
    table.insert(by_tab[id], section)
  end
  local out = {}
  for _, tab in ipairs(M.TABS) do
    local sections = by_tab[tab.id] or {}
    local errors, warnings = 0, 0
    local source = tab.id == "overview" and rep.sections or sections
    for _, section in ipairs(source) do
      local _, counts = tally(section)
      errors = errors + counts.error
      warnings = warnings + counts.warn
    end
    if tab.id == "overview" or #sections > 0 then
      local problems = errors + warnings
      out[#out + 1] = {
        id = tab.id,
        label = tab.label,
        badge = problems > 0 and problems or nil,
        badge_level = errors > 0 and "err" or "warn",
        rows = tab.id == "overview" and M.overview_rows(rep) or M.section_rows(sections),
      }
    end
  end
  return out
end

-- The window that is open, so a rerun fills it again.
local open_view

---Open the view over `rep`, or show `rep` in the one that is open.
---@param rep rb.health.Report
---@param name string? The filter the run was asked with, for the title.
function M.open(rep, name)
  local kit = rb.ui.kit
  local tabs = {}
  for i, tab in ipairs(M.tabs(rep)) do
    tabs[i] = {
      id = tab.id,
      label = tab.label,
      badge = tab.badge,
      badge_level = tab.badge_level,
      component = kit.Scroll.new({ rows = tab.rows }),
    }
  end
  local title = kit.text.line({ { text = "health", style = "ui.title" } })
  if name and name ~= "" then
    title:append(" · " .. name, "ui.muted")
  end
  if open_view and open_view.win:is_mounted() then
    open_view.tabs:set_tabs(tabs)
    open_view.win:update({ title = title })
    open_view.win:redraw()
    return open_view.win
  end
  local view = { name = name }
  view.tabs = kit.Tabs.new({ tabs = tabs })
  view.win = kit.Win.new({
    name = "health",
    style = "float",
    title = title,
    redraw = "manual",
    child = view.tabs,
    keys = {
      r = {
        function()
          M.request(view.name)
        end,
        desc = "rerun",
      },
    },
  })
  view.win:on("close", function()
    if open_view == view then
      open_view = nil
    end
  end)
  open_view = view
  return view.win:mount()
end

---Ask the session for a run and show it.
---@param name string?
function M.request(name)
  rb.ui.request("health", "run", { name = name }, {
    timeout_ms = 60000,
    on_reply = function(reply, err)
      if err or type(reply) ~= "table" then
        rb.ui.notify({ text = "health: " .. tostring(err or "no report"), level = "error" })
        return
      end
      M.open(M.combine(reply, name), name)
    end,
  })
end

return M
