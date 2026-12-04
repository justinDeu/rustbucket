-- Prompt: a dialog with one Input, as Neovim's `vim.ui.input`. It backs
-- `rb.ui.prompt(opts, on_done)`: Enter hands the value over, Esc and Ctrl-c
-- hand over nil.
--
--   rb.ui.prompt({ prompt = "Rename to", default = title }, function(value, ctx)
--     if value then return ctx.ipc.request("RenameSession", { session_id = ctx.session_id, title = value }) end
--   end)

local Win = require("rb.ui.kit.win")
local Input = require("rb.ui.kit.input")
local text = require("rb.ui.kit.text")

---@class rb.ui.PromptOpts
---@field prompt? string The window's title.
---@field default? string The value it starts with.
---@field placeholder? string Shown while the value is empty.
---@field multiline? boolean Shift-Enter (or Ctrl-j) breaks a line; Enter hands it over.
---@field max_height? integer Rows a multiline value grows to. Default 8.
---@field history? string A host history ring by name: Up and Down recall.
---@field secret? boolean Draw `*` for each character.
---@field max_bytes? integer
---@field width? integer|string Outer width. Default 60, at most 90% of the screen.
---@field win? rb.ui.kit.WinOpts More fields for the window.

---@class rb.ui.kit.Prompt: rb.ui.kit.Win
---@field input rb.ui.kit.Input
local Prompt = Win:extend("Prompt")

---@param opts rb.ui.PromptOpts
---@param on_done fun(value: string?, ctx: table): table?
function Prompt:init(opts, on_done)
  opts = opts or {}
  self.input = Input.new({
    id = "prompt",
    prompt = "❯ ",
    default = opts.default,
    placeholder = opts.placeholder,
    multiline = opts.multiline,
    max_height = opts.max_height,
    history = opts.history,
    secret = opts.secret,
    max_bytes = opts.max_bytes,
    focus = true,
  })
  local footer = text.line()
  footer:append("enter", "ui.key")
  footer:append(opts.multiline and " done  " or " submit  ", "ui.key.desc")
  if opts.multiline then
    footer:append("S-enter", "ui.key")
    footer:append(" newline  ", "ui.key.desc")
  end
  footer:append("esc", "ui.key")
  footer:append(" cancel", "ui.key.desc")
  local spec = {
    style = "dialog",
    title = opts.prompt,
    width = opts.width or 60,
    max_width = "90%",
    child = self.input,
    default_keys = false,
    footer = footer,
    zindex = require("rb.ui.kit.styles").zindex(),
    redraw = "manual",
  }
  for key, value in pairs(opts.win or {}) do
    spec[key] = value
  end
  Prompt.super.init(self, spec)
  self.done = false
  self.input:on("submit", function(_, value, ctx)
    if self.done then
      return false
    end
    self.done = true
    self:unmount()
    if on_done then
      local result = on_done(value, ctx)
      return type(result) == "table" and result or false
    end
    return false
  end)
  self:on("close", function(_, ctx)
    if not self.done then
      self.done = true
      if on_done then
        on_done(nil, ctx)
      end
    end
  end)
end

---What `rb.ui.prompt` does: open a Prompt. `on_done(value, ctx)` gets the
---value on Enter, or nil when the window closed without it. What it returns
---for a value is a command result. Returns the window.
---@param opts rb.ui.PromptOpts?
---@param on_done fun(value: string?, ctx: table): table?
---@return rb.ui.kit.Prompt
function Prompt.open(opts, on_done)
  if opts ~= nil and type(opts) ~= "table" then
    error("rb.ui.prompt: opts must be a table", 2)
  end
  if type(on_done) ~= "function" then
    error("rb.ui.prompt: on_done must be a function", 2)
  end
  return Prompt.new(opts, on_done):mount()
end

return Prompt
