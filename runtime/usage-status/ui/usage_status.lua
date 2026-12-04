local usage = require("rb.ui.usage_status")

-- Setup uses init.lua plugin declarations and adds the default segments.
-- A later UI callback can replace the statusline panel and draw segments by
-- id with rb.ui.statusline.segment_render. Declare segments = {} to keep
-- them out of the default composition.
rb.plugin.setup(function(opts)
  usage.configure(opts)
  local segments = opts.segments
  if type(segments) ~= "table" then
    segments = usage.defaults.segments
  end
  local group = opts.group
  if group ~= "left" and group ~= "center" and group ~= "right" then
    group = usage.defaults.group
  end
  for _, id in ipairs(segments) do
    rb.ui.statusline.insert("default", group, id)
  end
end)
