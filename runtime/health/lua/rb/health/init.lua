-- `rb.health`: the health checks of rustbucket, as `:checkhealth` is Neovim's.
--
-- A run is the core checks (`rb.health.core`) and then the check of every
-- enabled component and plugin that ships a health module: `rb.<name>.health`
-- for a component of the runtime, `<name>.health` for a plugin (the manifest's
-- `health` key names another). The module returns `{ check = function(h) end }`.
-- A check that raises costs only itself: it becomes an error line and the run
-- goes on.
local report = require("rb.health.report")
local core = require("rb.health.core")

local M = {}

M.report = report
M.core = core

local LABEL = { ok = "OK", info = "INFO", warn = "WARNING", error = "ERROR" }

---Whether a `require` failed because the module does not exist.
local function missing(err, module)
  return tostring(err):find("module '" .. module .. "' not found", 1, true) ~= nil
    or tostring(err):find("module " .. module .. " not found", 1, true) ~= nil
end

local first_line = require("rb.util.str").first_line

---Run one check function into `rep`. A failure is an error item.
---@param rep rb.health.Report
---@param name string
---@param check fun(h: table)
local function guarded(rep, name, check)
  local h = report.writer(rep, name)
  local ok, err = pcall(check, h)
  if not ok then
    -- The failure goes where the check was writing, or in a section of its own.
    local last = rep.sections[#rep.sections]
    if not (last and last.source == name) then
      h.start(name)
    end
    h.error("the health check failed: " .. first_line(err), "Run it again with /health " .. name .. " to see if it repeats.")
  end
end

---The enabled components and plugins, in load order, with their health module.
---@return { name: string, module: string }[]
function M.sources()
  local ok, facts = pcall(rb.diag.facts)
  local rows = {}
  if not ok then
    return rows
  end
  for _, plugin in ipairs(facts.plugins or {}) do
    if plugin.enabled and plugin.health then
      rows[#rows + 1] = { name = plugin.name, module = plugin.health }
    end
  end
  return rows
end

---Run the health checks. `name` limits the run to `core` or to one component
---or plugin.
---@param name string?
---@return rb.health.Report
function M.run(name)
  local rep = report.new()
  if name == nil or name == "" or name == "core" then
    guarded(rep, "core", core.check)
  end
  if name == "core" then
    return rep
  end
  for _, source in ipairs(M.sources()) do
    if name == nil or name == "" or name == source.name then
      local ok, module = pcall(require, source.module)
      if ok then
        if type(module) == "table" and type(module.check) == "function" then
          guarded(rep, source.name, module.check)
        else
          local h = report.writer(rep, source.name)
          h.start(source.name)
          h.error(source.module .. " has no check(h) function")
        end
      elseif not missing(module, source.module) then
        local h = report.writer(rep, source.name)
        h.start(source.name)
        h.error(source.module .. " does not load: " .. first_line(module))
      end
    end
  end
  return rep
end

---The report as plain text, for the CLI and for a notice.
---@param rep rb.health.Report
---@return string
function M.format_text(rep)
  local lines = {}
  for _, section in ipairs(rep.sections) do
    lines[#lines + 1] = "## " .. section.name
    for _, item in ipairs(section.items) do
      local text = LABEL[item.level] .. " " .. item.msg:gsub("\n", "\n    ")
      lines[#lines + 1] = "- " .. text
      for _, advice in ipairs(item.advice) do
        lines[#lines + 1] = "    - " .. advice
      end
    end
    lines[#lines + 1] = ""
  end
  local counts = report.counts(rep)
  lines[#lines + 1] =
    string.format("%d ok, %d info, %d warnings, %d errors", counts.ok, counts.info, counts.warn, counts.error)
  return table.concat(lines, "\n")
end

return M
