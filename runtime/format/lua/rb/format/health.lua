-- The health check of the format component: every formatter named in
-- `rb.opt.format.formatters_by_ft` resolves and its program is on PATH.
local format = require("rb.format")

local M = {}

---@param h table
function M.check(h)
  h.start("format")
  local config = format.options()
  if config.format_after_edit then
    h.ok("files the model edits are formatted after the edit")
  else
    h.info("format_after_edit is off: only /format formats")
  end
  local by_ft = config.formatters_by_ft or {}
  local filetypes = {}
  for filetype in pairs(by_ft) do
    filetypes[#filetypes + 1] = filetype
  end
  table.sort(filetypes)
  if #filetypes == 0 then
    h.info("no formatter is configured", "Set rb.opt.format.formatters_by_ft, such as { rust = { \"rustfmt\" } }.")
    return
  end
  local checked = {}
  for _, filetype in ipairs(filetypes) do
    for _, name in ipairs(by_ft[filetype]) do
      if not checked[name] then
        checked[name] = true
        local def, reason = format.resolve(name, config)
        if not def then
          h.error(filetype .. ": " .. reason, "Define it in rb.opt.format.formatters, or use a built-in name.")
        elseif rb.process.which(def.command) then
          h.ok(name .. " (" .. def.command .. ") is installed")
        else
          h.warn(
            name .. " is set for " .. filetype .. " but " .. def.command .. " is not on PATH",
            "Install " .. def.command .. ", or drop " .. name .. " from formatters_by_ft." .. filetype .. "."
          )
        end
      end
    end
  end
end

return M
