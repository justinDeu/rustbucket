# util

Helpers the runtime and plugins share. Before this component, each of them
wrote its own `trim` and its own value printer. Now they call `rb.util`.

The component has no options, no tool and no switch. The other components
load through it. It is plain Lua, so it works in the session VM and in the UI
VM alike.

## Using it

Each module is a field of `rb.util`, loaded on first use. `require` reaches
the same table:

```lua
local str = require("rb.util.str")
rb.util.str.trim("  hi ") -- "hi"
```

A plugin may rely on `rb.util`. The functions and their results stay as this
page describes them until the next major version of the runtime API. A
plugin that uses it lists `util` in `depends` so that `rustbucket plugin test` loads
it:

```json
{ "depends": { "util": ">=1" } }
```

## rb.util.str

- `trim(s)` removes white space from both ends. `str.trim("  a ")` is `"a"`.
- `is_blank(s)` is true for empty text, white space only text and `nil`.
  `str.is_blank(" \n")` is `true`.
- `split_lines(text)` splits at line feeds and keeps the empty lines. A final
  line feed adds one empty line. `str.split_lines("a\n\nb")` is `{ "a", "", "b" }`.
- `truncate_chars(s, max, ellipsis?)` cuts to `max` codepoints and ends in
  `…` (or `ellipsis`) when it cut. Text that is not valid UTF-8 comes back
  whole. `str.truncate_chars("abcd", 2)` is `"ab…"`. For terminal cells use
  `rb.text.truncate`.

## rb.util.tbl

- `extend(target, source)` copies the fields of `source` into `target` and
  returns `target`. A `nil` source copies nothing.
  `tbl.extend({ a = 1 }, { b = 2 })` is `{ a = 1, b = 2 }`.
- `inspect(value)` shows a value on one line. Lists look like `[1, "a"]`,
  maps like `{ a: 1, b: 2 }` with sorted keys, `nil` is `null`.
  `tbl.inspect({ b = { true }, a = 1 })` is `{ a: 1, b: [true] }`.

## Not here

Paths, timers and async waits have a host primitive (`rb.path`,
`rb.timer`, `rb.async`) and the runtime wrapped none of them twice, so
`rb.util` has no module for them. A helper joins the component when two
callers write the same code.
