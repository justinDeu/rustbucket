-- The layout presets of `rb.ui.kit.pick`: the shapes a picker window takes.
-- A preset is a table of `rb.ui.win.open` fields (the geometry; the chrome
-- comes from `rb.ui.kit.styles`) plus `preview`, where the preview pane
-- goes when the picker has one: "right", "bottom" or "hidden". Change a
-- shipped one in `init.lua` or add your own.

local M = {}

---@type table<string, table>
M.presets = {
  -- The shape the native box had: a centered window over the screen.
  default = {
    width = "85%",
    max_width = 150,
    min_width = 40,
    height = "65%",
    max_height = 32,
    min_height = 10,
    preview = "right",
  },
  -- The list stacked over the preview, as telescope's vertical layout.
  vertical = {
    width = "90%",
    max_width = 200,
    min_width = 50,
    height = "85%",
    preview = "bottom",
  },
  -- A full-width pane docked to the bottom edge, as ivy's counsel buffers.
  ivy = {
    dock = "bottom",
    height = "40%",
    max_height = 30,
    preview = "right",
  },
  -- A compact menu under the input cursor.
  dropdown = {
    relative = "cursor",
    anchor = "NW",
    at = "SW",
    width = "fit",
    max_width = 60,
    height = "fit",
    max_height = 12,
    preview = "hidden",
  },
  -- A short chooser against the top edge: the input and the status line
  -- stay in view.
  select = {
    anchor = "N",
    at = "N",
    width = 44,
    min_width = 20,
    height = "fit",
    max_height = "60%",
    preview = "right",
  },
  -- A pane docked to the right edge.
  sidebar = {
    dock = "right",
    width = 46,
    preview = "bottom",
  },
}

---The preset `name`, as a fresh table. `nil` means the `default` preset.
---An unknown name is an error that lists the presets.
---@param name string?
---@return table
function M.resolve(name)
  local preset = M.presets[name or "default"]
  if not preset then
    local names = {}
    for key in pairs(M.presets) do
      names[#names + 1] = key
    end
    table.sort(names)
    error(("rb.ui.kit.pick: no preset %q (the presets are %s)"):format(name, table.concat(names, ", ")), 3)
  end
  local out = {}
  for key, value in pairs(preset) do
    out[key] = value
  end
  return out
end

return M
