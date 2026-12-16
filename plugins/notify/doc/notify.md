# Terminal notifications

Enable `notify` in `/plugins` and choose `bell` for `terminal`, or add this entry
to the `spec` list in your `init.lua`:

```lua
{ "notify", opts = { terminal = "bell" } },
```

The plugin sends one notification when a turn finishes, including on error.
Cancelled turns stay quiet. A question or a batch of tool approvals also
triggers a notification. Set `on_turn_end = false` or `on_input = false` in
`opts` to turn off either group. Notifications work even with the terminal
focused.

| `terminal` | What Rustbucket sends |
| --- | --- |
| `bell` | One BEL byte. The terminal decides whether to play a sound, flash or stay silent. |
| `osc777` (default) | A desktop notification with a title and message. |
| `osc9` | A desktop notification with a message. |
| `off` | No terminal notifications. On-screen messages still work. |

The selected method also applies to `rb.ui.desktop_notify`, notices with
`desktop = true` and the `desktop` message view. With the plugin disabled,
explicit requests still use OSC 777 and there are no automatic alerts.
