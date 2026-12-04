-- Cobalt2: Wes Bos's deep blue theme with yellow highlights.

rb.ui.theme.register("cobalt2", {
  palette = {
    -- ground
    bg_dim       = "#0d1f2d",
    bg_alt       = "#15232d",
    bg           = "#193549",
    bg_raised    = "#1d3b52",
    bg_highlight = "#1f4662",
    selection_bg = "#0050a4",
    selection_fg = "#ffffff",
    border_dim   = "#234e6d",
    border       = "#2d5a7b",
    fg_dim       = "#8a9ba8",
    fg_alt       = "#e1efff",
    fg           = "#ffffff",
    cursor       = "#ffc600",
    -- hues
    red          = "#ff628c",
    orange       = "#ff9d00",
    yellow       = "#ffc600",
    green        = "#3ad900",
    teal         = "#80ffbb",
    cyan         = "#9effff",
    blue         = "#0088ff",
    purple       = "#fb94ff",
    -- roles
    accent       = "yellow",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#1d4033",
    warn_bg      = "#3a3d2c",
    err_bg       = "#3d2c45",
    info_bg      = "#1c4060",
  },
  styles = {
    ["syntax.comment"] = { fg = "blue", italic = true },
    ["syntax.keyword"] = { fg = "orange" },
    ["syntax.function"] = { fg = "yellow" },
    ["markdown.heading"] = { fg = "yellow", bold = true },
    ["markdown.heading.1"] = { fg = "yellow", bold = true, underline = true },
  },
})
