# export

`/export` and `rustbucket sessions export` write a session as Markdown. This
component renders it, in Lua, so you can change the format.

## The module

`rb.export.markdown` returns a table. `render(session)` takes the session as
`rb.session.transcript()` returns it and answers the whole text. The default
is split into small functions, each one a field of the table:

| Function | Makes |
|---|---|
| `header(session)` | the marker, the title and the lines about the session, up to the rule |
| `message(message, asked)` | one message: its heading and its blocks |
| `block(block, asked)` | one content block, or `nil` to leave it out |
| `fenced(lang, text)`, `capped(text)` | a code fence long enough for its text, and text cut at `TOOL_TEXT_MAX` characters |
| `format_time`, `human_bytes`, `describe_image`, `trim_end` | the small formatters |

The default output is the one the Rust renderer wrote before this moved to
Lua, byte for byte. A golden test holds it.

## Changing it

Replace one function from `init.lua`:

```lua
local md = require("rb.export.markdown")
local block = md.block
md.block = function(b, asked)
  if b.type == "tool_result" then
    return nil -- no tool output in my exports
  end
  return block(b, asked)
end
```

That change reaches the session VM. `/export` runs in the daemon and
`rustbucket sessions export` runs with no daemon, and both build a small VM of their
own that loads no `init.lua`. To change what they write, put a module in your
config directory at `lua/rb/export/markdown.lua`. It replaces the
component's and must return a table with a `render` function:

```lua
-- ~/.config/rustbucket/lua/rb/export/markdown.lua
return {
  render = function(session)
    return "# " .. session.title .. "\n" .. #session.messages .. " messages\n"
  end,
}
```

The text should start with `<!-- rustbucket export -->`. A later export
replaces a file only when the file starts with that line, so the host adds it
when the module leaves it out. A module that raises, or that returns something
other than a string, makes the export fail with its message. No file is
written.

`/export` and `rustbucket sessions export` also give each `tool_use` and `tool_result`
block an `input_text`, the input as pretty JSON, so an integer above the
largest 64-bit signed one keeps its digits. `rb.session.transcript()` has no
such field, and the default module encodes the input itself then.

## What stays in Rust

`rb.session.transcript()` reads the saved session. The JSON lines export
(`rustbucket sessions export --format jsonl`) is a dump of
the same records and stays in Rust, with the file naming, the marker check
and the write.

## Options

`rb.opt.export.enabled = false` turns the component off in sessions. The
export commands render with the bundled module either way.
