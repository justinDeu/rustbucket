# usage-status

Four statusline segments that show how much of the session you have used:
`context`, `cost`, `limits` and `cache`. This runtime component has a UI half
only. It needs `ui`, whose `default` statusline it puts them into, and goes
off, quietly, when `ui` is off.

Every segment reads the status the daemon sends (`state.status`), so a second
client of the same session shows the same figures.

## Segments

| Id | Shows | Hidden when |
|---|---|---|
| `context` | `ctx 24.1k/200k (12%)`: the tokens the last request filled, cached tokens included, the model's window, and the share, dim. With no known window, only `ctx 24.1k` | nothing has been sent yet |
| `cost` | `$0.84`, what the session has cost. Below half the last decimal it reads `<$0.01`. From $100 it shows whole dollars, from $10000 thousands (`$12.0k`) | the total is zero, or the daemon could not price a response. A subscription provider has no dollar cost |
| `limits` | `5h 62% left · wk 80% left`, the share left in a subscription's 5-hour window and its weekly cap | the provider reports no windows |
| `cache` | `cache 92%`, the share of the last request's prompt read from the provider's cache | no response yet, or the provider reports no cache tokens |

Style:

- `context` is body text while there is room. It turns to `status.warn` from
  `warn_context_pct` used (80) and to `status.err` from `error_context_pct`
  (95). The share follows the color once it warns.
- `limits` colors each window by how much of it is used, with the same two
  thresholds: warning at 20% left, error at 5% left.
- A segment may draw in parts with their own styles: its render function
  returns `spans = { { text, style }, ... }`.

## Options

Set them as `rb.opt.usage_status` in `init.lua`:
`rb.opt.usage_status = { cost_decimals = 3 }`. The name has an underscore.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `segments` | list of strings | `context`, `limits`, `cost` | the segments to put into the default statusline, in order. Ids: `limits`, `cost`, `context`, `cache` |
| `group` | `left`, `center` or `right` | `left` | the group they go into |
| `warn_context_pct` | integer, 1 to 100 | `80` | where `context` and `limits` show their warning color |
| `error_context_pct` | integer, 1 to 100 | `95` | where they show their error color |
| `cost_decimals` | integer, 0 to 4 | `2` | decimals of the cost below $100 |

The component puts the segments in with `rb.ui.statusline.insert` during
setup, before your `init.lua` UI calls run. A segment goes to the end of the
group, so with the default options they follow `model`, `cwd` and `git` on
the left. The list may name a segment of a plugin.

## Changing one segment

To change how one segment reads, set a hook on its id and leave the rest of
the line alone. This shows `context` as the share alone:

```lua
rb.ui.hook.set("statusline.segment", function(state)
  local context = state.status and state.status.context
  if not context or not context.percent then
    return nil
  end
  return { text = "ctx " .. math.floor(context.percent) .. "%", style = "body.dim" }
end, { key = "context" })
```

`rb.opt.ui.statusline.segments.cost = { hide = true }` hides a segment. The
[status line section of ui.md](ui.md#customizing-the-status-line) has more
examples, adding a segment of your own among them.

## Your own statusline

A `statusline` panel your `init.lua` replaces draws its own line, and the
default composition never shows. Reach for this only when the line's whole
shape is yours: a hook or an option changes one segment without it. Set `segments = {}` so the component inserts
nothing, and place the segments by id:

```lua
rb.opt.usage_status = { segments = {} }
rb.ui.panel.replace("statusline", {
  render = function(ctx)
    local spans = {}
    for _, id in ipairs({ "context", "cost", "limits" }) do
      local seg = rb.ui.statusline.segment_render(id, ctx.state)
      if seg then
        spans[#spans + 1] = { text = " " .. seg.text .. " ", style = seg.style }
      end
    end
    return { kind = "line", style = "ui.statusline.bg", spans = spans }
  end,
})
```

`segment_render` returns nothing for a hidden segment. The options apply to a
segment drawn this way as well.

A `rb.ui.statusline.patch` of the `default` composition in `init.lua` runs
after the component's setup and can replace its segment lists. Explicit
`rb.opt.ui.statusline` fields apply last.
