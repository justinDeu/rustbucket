# Prompt suggestions

This plugin is off by default. Open `/plugins`, select `suggestions`, pick
the model and toggle the Plugin row to On. The same menu lets you disable it or reset
saved overrides. You can also add it to your existing plugin spec in
`init.lua` to enable it. Remove the entry or set `enabled = false` to turn it off.

```lua
rb.plugins.setup({ spec = {
  { "suggestions", opts = { model = "small" } },
} })
```

Choose `provider/model` to pin a model, or `session` for the current one.
The default `small` uses your small model and falls back to the session model.

After a completed reply with an empty prompt, the TUI can request a short
follow-up. This costs an extra model request. The model receives up to the
last 1,500 characters of the final answer's last text block. This can include
sensitive information from the conversation. No draft, tool blocks or
reasoning blocks are included.

Press Tab to put the suggestion into the prompt. Edit it or press Enter to
send it. Typing your own message dismisses the suggestion. No model call is
made for headless sessions without a TUI.
