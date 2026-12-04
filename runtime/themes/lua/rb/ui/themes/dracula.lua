-- Dracula: the purple and pink dark theme.

rb.ui.theme.register("dracula", {
  palette = {
    -- ground
    bg_dim       = "#191a21",
    bg_alt       = "#21222c",
    bg           = "#282a36",
    bg_raised    = "#2f3142",
    bg_highlight = "#343746",
    selection_bg = "#44475a",
    selection_fg = "#f8f8f2",
    border_dim   = "#3a3c4e",
    border       = "#565970",
    fg_dim       = "#6272a4",
    fg_alt       = "#d8d8d2",
    fg           = "#f8f8f2",
    cursor       = "#f8f8f2",
    -- hues
    red          = "#ff5555",
    orange       = "#ffb86c",
    yellow       = "#f1fa8c",
    green        = "#50fa7b",
    teal         = "#8be9fd",
    cyan         = "#8be9fd",
    blue         = "#8be9fd",
    purple       = "#bd93f9",
    -- roles
    accent       = "purple",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "cyan",
    -- tints
    ok_bg        = "#263a2e",
    warn_bg      = "#3a3b2f",
    err_bg       = "#3d2630",
    info_bg      = "#263a43",
  },
  styles = {
    ["syntax.keyword"] = { fg = "#ff79c6" },
    ["markdown.heading.3"] = { fg = "#ff79c6", bold = true },
  },
})
