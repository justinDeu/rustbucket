-- Statusline panel — renders the composed default statusline.

rb.ui.panel.register("statusline", {
  description = "Status bar",

  render = function(ctx)
    -- The state already carries the frame fields (ui.mode, ui.nav,
    -- ui.search, diagnostics): the runtime patches them in, with the
    -- revision the surface caches hash. A panel must not write into the
    -- shared state itself.
    local state = ctx.state or {}
    -- The input owns the restart hint. Even custom segments that show
    -- diagnostics should not repeat it. Leave the shared frame untouched.
    for _, diagnostic in ipairs(state.diagnostics or {}) do
      if diagnostic.kind == "config_stale" then
        local filtered = {}
        for _, item in ipairs(state.diagnostics) do
          if item.kind ~= "config_stale" then filtered[#filtered + 1] = item end
        end
        local copy = {}
        for key, value in pairs(state) do copy[key] = value end
        copy.diagnostics = filtered
        state = copy
        break
      end
    end

    if rb.ui.statusline and rb.ui.statusline.render then
      local width = ctx.area and ctx.area.width
      -- The line starts under the first typed letter of the input box: the
      -- composer keeps one cell at each edge already.
      local indent = 0
      if width then
        local geometry = rb.ui.input.geometry(width)
        indent = math.max(0, geometry.left + geometry.prefix_width - 1)
        indent = math.min(indent, math.floor(width / 4))
        width = width - 2 * indent
      end
      local node
      if state.recap and width then
        node = require("rb.ui.panels.recap").footer(state, width)
      end
      node = node or rb.ui.statusline.render("default", state, width)
      if node then
        if indent > 0 and node.kind == "line" then
          local pad = { text = string.rep(" ", indent) }
          table.insert(node.spans, 1, pad)
          node.spans[#node.spans + 1] = pad
        end
        return node
      end
    end

    local segments = {}
    local mode = (state.ui and state.ui.mode) or "normal"
    segments[#segments + 1] = mode:upper()

    local perm = (state.permission and state.permission.current_mode)
      or (state.session and state.session.permission_mode)
      or "—"
    segments[#segments + 1] = perm

    local provider = (state.provider and state.provider.current)
      or (state.session and state.session.provider)
      or "—"
    local model = (state.model and state.model.current)
      or (state.session and state.session.model)
      or "—"
    segments[#segments + 1] = provider .. "/" .. model

    local cwd = state.working_dir
      or (state.session and state.session.cwd)
      or "—"
    segments[#segments + 1] = cwd

    return {
      kind = "line",
      style = "ui.statusline.bg",
      spans = {
        {
          text = table.concat(segments, "  ·  "),
        },
      },
    }
  end,
})
