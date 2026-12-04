-- Rustbucket: the bundled default. A warm grey ground with a red undertone,
-- a rust accent, and copper and amber highlights. Cool hues stay muted so
-- the warm ones lead.

rb.ui.theme.register("rustbucket", {
  palette = {
    -- ground
    bg_dim       = "#121110",
    bg_alt       = "#191716",
    bg           = "#1e1c1b",
    bg_raised    = "#272423",
    bg_highlight = "#2c2826",
    selection_bg = "#45291f",
    selection_fg = "#f0e6dd",
    border_dim   = "#2f2b29",
    border       = "#48413d",
    fg_dim       = "#8d837c",
    fg_alt       = "#bfb5ac",
    fg           = "#e4dcd4",
    cursor       = "#e0734c",
    -- hues
    red          = "#e0675e",
    orange       = "#e8915c",
    yellow       = "#e2bb6f",
    green        = "#a8bd7c",
    teal         = "#86b3a4",
    cyan         = "#8db8c2",
    blue         = "#87a3c4",
    purple       = "#bf96bd",
    -- rust and its two companions
    rust         = "#d9653b",
    copper       = "#d79a74",
    ember        = "#f0a35e",
    -- roles
    accent       = "rust",
    ok           = "green",
    warn         = "yellow",
    err          = "red",
    info         = "copper",
    -- tints
    ok_bg        = "#22271c",
    warn_bg      = "#2d2719",
    err_bg       = "#33201d",
    info_bg      = "#30241d",
  },

  -- Where the shared map reaches for cool hues, rustbucket stays warm.
  styles = {
    ["markdown.heading"]     = { fg = "rust", bold = true },
    ["markdown.heading.1"]   = { fg = "rust", bold = true, underline = true },
    ["markdown.heading.2"]   = { fg = "ember", bold = true },
    ["markdown.heading.3"]   = { fg = "copper", bold = true },
    ["markdown.list.bullet"] = { fg = "rust" },
    ["markdown.list.number"] = { fg = "copper" },
    ["markdown.code.inline"] = { fg = "copper", bg = "bg_raised" },
    ["markdown.quote.bar"]   = { fg = "rust" },
    ["markdown.link"]        = { fg = "ember", underline = true },

    ["syntax.keyword"]       = { fg = "rust" },
    ["syntax.function"]      = { fg = "yellow" },
    ["syntax.type"]          = { fg = "ember" },
    ["syntax.macro"]         = { fg = "orange" },
    ["syntax.number"]        = { fg = "purple" },
    ["syntax.constant"]      = { fg = "purple" },
    ["syntax.operator"]      = { fg = "fg_alt" },
    ["syntax.string.escape"] = { fg = "copper" },
    ["syntax.option"]        = { fg = "copper" },
    ["syntax.envvar"]        = { fg = "copper" },

    ["ui.transcript.thinking"] = { fg = "fg_dim", italic = true },
    ["ui.list.match"]          = { fg = "ember", bold = true },
    ["ui.autocomplete.match"]  = { fg = "ember", bold = true },
    ["ui.picker.match"]        = { fg = "ember", bold = true },
    ["search.match"]           = { bg = "copper", fg = "bg" },
    ["search.match.active"]    = { bg = "rust", fg = "bg", bold = true },
  },
})
