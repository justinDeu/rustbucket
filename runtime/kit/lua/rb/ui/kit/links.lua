-- The generic highlight groups: each `ui.*` group the kit and the UI draw
-- with, as a spec in palette names or a link to another group. A theme is a
-- palette, so these resolve through the active theme at draw time. A theme's
-- own `styles` and your `rb.ui.hl.set` in `init.lua` both beat them, and the
-- first default of a name stands.
--
-- The kit declares them with `default = true` as it loads. The UI depends on
-- the kit, so these come before the UI's surface groups
-- (`rb.ui.hl.<surface>`) and its content vocabulary (`rb.ui.hl.base`).

local M = {}

---@type table<string, string|table>
M.links = {
  ["ui.accent"] = { fg = "accent" },
  ["ui.backdrop"] = { bg = "bg_dim" },
  ["ui.badge.err"] = { bg = "err_bg", fg = "err", bold = true },
  ["ui.badge.info"] = { bg = "info_bg", fg = "info", bold = true },
  ["ui.badge.ok"] = { bg = "ok_bg", fg = "ok", bold = true },
  ["ui.badge.warn"] = { bg = "warn_bg", fg = "warn", bold = true },
  ["ui.border"] = { fg = "border", bg = "bg_raised" },
  ["ui.border.focus"] = { fg = "accent", bg = "bg_raised" },
  ["ui.err"] = { fg = "err" },
  ["ui.footer"] = "body.dim",
  ["ui.gauge"] = { fg = "info" },
  ["ui.gauge.err"] = { fg = "err" },
  ["ui.gauge.track"] = { fg = "border_dim" },
  ["ui.gauge.warn"] = { fg = "warn" },
  ["ui.info"] = { fg = "info" },
  ["ui.input"] = { bg = "bg_highlight", fg = "fg" },
  ["ui.key"] = { fg = "info", bold = true },
  ["ui.key.desc"] = "body.dim",
  ["ui.kv.key"] = { fg = "fg_dim" },
  ["ui.kv.value"] = { fg = "fg" },
  ["ui.list.detail"] = { fg = "fg_dim" },
  ["ui.list.disabled"] = { fg = "fg_dim", italic = true },
  ["ui.list.item"] = { fg = "fg" },
  ["ui.list.marker"] = { bg = "selection_bg", fg = "accent", bold = true },
  ["ui.list.match"] = { fg = "orange", bold = true },
  ["ui.list.section"] = { fg = "info", bold = true },
  ["ui.list.selected"] = { bg = "selection_bg", fg = "fg", bold = true },
  ["ui.list.selected.detail"] = { bg = "selection_bg", fg = "fg_alt" },
  ["ui.msg.debug"] = { fg = "fg_dim" },
  ["ui.msg.err"] = { fg = "err" },
  ["ui.msg.info"] = { fg = "info" },
  ["ui.msg.title"] = { fg = "fg", bold = true },
  ["ui.msg.warn"] = { fg = "warn" },
  ["ui.muted"] = { fg = "fg_dim" },
  ["ui.normal"] = { bg = "bg_raised", fg = "fg" },
  ["ui.ok"] = { fg = "ok" },
  ["ui.rule"] = { fg = "border_dim" },
  ["ui.table.header"] = { fg = "fg_dim", bold = true },
  ["ui.table.row"] = { fg = "fg" },
  ["ui.tabs.active"] = { fg = "fg", bold = true },
  ["ui.tabs.inactive"] = { fg = "fg_dim" },
  ["ui.tabs.indicator"] = { fg = "accent" },
  ["ui.tabs.rule"] = { fg = "border_dim" },
  ["ui.text"] = "body",
  ["ui.title"] = { fg = "accent", bold = true },
  ["ui.warn"] = { fg = "warn" },
}

---Declare every entry of `M.links` as a default, in name order.
function M.register()
  require("rb.ui.hl.declare")(M.links)
end

return M
