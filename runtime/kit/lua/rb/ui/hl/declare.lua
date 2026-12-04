-- Declare a surface's default highlight groups: each entry is a link target
-- (a group name) or a spec in palette names (`{ fg = "accent", bold = true }`).
-- Names are declared in sorted order, so the first default of a name stands
-- the same way on every load.

---@param defaults table<string, string|table>
return function(defaults)
  local names = {}
  for name in pairs(defaults) do
    names[#names + 1] = name
  end
  table.sort(names)
  for _, name in ipairs(names) do
    local entry = defaults[name]
    local spec = { default = true }
    if type(entry) == "table" then
      for k, v in pairs(entry) do
        spec[k] = v
      end
    else
      spec.link = entry
    end
    rb.ui.hl.set(name, spec)
  end
end
