# format

Formatters for the files the model edits. The component runs your formatter
on a file after the model wrote it, and `/format` runs it on demand. It works
like conform.nvim: you name the formatters per file type, and each formatter
is data.

This runtime component has a session half only. `rb.opt.format.enabled =
false` turns it off.

## Options

Set them as `rb.opt.format`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | the whole component |
| `format_after_edit` | boolean | `false` | format each file `edit_file` and `write_file` wrote |
| `formatters_by_ft` | map | `{}` | file type to a list of formatter names, run in order |
| `formatters` | map | `{}` | formatter name to a definition. Adds to or changes the built-in ones |
| `max_bytes` | integer | `1048576` | files over this size are not formatted |

Nothing is formatted until `formatters_by_ft` names a formatter for the file
type. A file type with no entry is left alone, with no note.

```lua
rb.opt.format.format_after_edit = true
rb.opt.format.formatters_by_ft = {
  rust = { "rustfmt" },
  lua = { "stylua" },
  python = { "ruff_format" },
  javascript = { "prettier" },
}
```

## Formatters

A definition has these fields.

| Field | Default | Meaning |
|---|---|---|
| `command` | none | the program, found on `PATH`. Required for a name that is not built in |
| `args` | `{}` | its arguments |
| `stdin` | `true` | send the file on standard input and take standard output as the result. Off: the program rewrites the file its arguments name |
| `exit_codes` | `{ 0 }` | the exit codes that count as success |
| `timeout_ms` | `10000` | kill the program after this long |
| `cwd` | `"file"` | `"file"` runs in the file's directory, `"project"` in the session's |
| `env` | none | variables added for the program |

Arguments may use `$FILENAME` (the absolute path), `$DIRNAME`,
`$RELATIVE_FILEPATH` (relative to the session directory) and `$EXTENSION`.

A name you define in `formatters` that is also built in changes the built-in
one field by field. Your fields win.

### Built in

| Name | Runs |
|---|---|
| `rustfmt` | `rustfmt --edition 2021` |
| `stylua` | `stylua --search-parent-directories --stdin-filepath $FILENAME -` |
| `prettier` | `prettier --stdin-filepath $FILENAME` |
| `ruff_format` | `ruff format --stdin-filename $FILENAME -` |
| `gofmt` | `gofmt` |

All five read standard input.

### Your own

```lua
rb.opt.format.formatters = {
  rustfmt = { args = { "--edition", "2024" } },
  black = { command = "black", args = { "-q", "-" } },
  clang = { command = "clang-format", args = { "-i", "$FILENAME" }, stdin = false },
}
rb.opt.format.formatters_by_ft = { python = { "black" }, c = { "clang" } }
```

## A chain

Several names for one file type run in order. Each starts from the output of
the one before. The file is written once, after the last one succeeded. A
formatter with `stdin = false` finds the chain's text so far in the copy it is given.

## After an edit

With `format_after_edit = true` the component formats exactly the paths the
edit tool reported as written. It never touches another file.

- A file that changed shows `formatted src/a.rs with rustfmt` to you. The
  model does not see that line.
- A file with no formatter for its type gives no note.
- A failure adds a note to the tool result the model reads:

```
[format] rustfmt failed on src/a.rs: exit 1: error: expected item. The file was left as it was.
```

The same happens when the program is missing, times out, or prints nothing
for a file that was not empty. A failed run writes nothing. The file stays as
the model wrote it, also when an earlier formatter of the chain had worked.

## /format

`/format <path>` formats one file. `/format` with no path formats every file
the model edited in this session. It works when `format_after_edit` is off.

The path is relative to the session directory. It must be inside the session
directory or a directory added with `/add-dir`. The reply has one line per
file.

```
src/a.rs: formatted with rustfmt
src/b.rs: unchanged
a.py: no formatter for python
src/c.py: failed: exit 1: error: invalid syntax (ruff_format)
```

## Lua API

The component's module is `require("rb.format")`, also `rb.format`. A plugin
or a command of your own can run the same formatters the hook does. The
module needs the session VM. It reads `rb.opt.format` on every call, so a
change shows at once.

| Function | Does |
|---|---|
| `resolve(name, config?)` | The definition of formatter `name`, with the built-in one and your entry in `formatters` merged field by field, and the defaults filled in (`stdin = true`, `cwd = "file"`). Returns the table with a `name` field, or `nil` and the reason: `unknown formatter x`, or `formatter x has no command`. `config` is a table in the shape of `rb.opt.format`, for a test. |
| `formatters_for(path, config?)` | The names `formatters_by_ft` gives the file type of `path`, as a new list, and the file type. A path with no known type gives `{}` and `nil`. A type with no entry gives `{}` and the type. |
| `run(path, opts?)` | Formats the file at the absolute `path`. See below. |
| `format_path(path, opts?)` | The same call as `run`. It exists for callers that read better with the longer name. |

`run` options:

| Field | Meaning |
|---|---|
| `cwd` | the session's directory. Default: the file's own |
| `formatters` | formatter names to run in place of `formatters_by_ft` |
| `deadline` | a time of `os.time` the whole run must end by. Each formatter's timeout shrinks to what is left |

It returns a table:

| Field | Meaning |
|---|---|
| `ok` | `false` when a formatter failed or the file could not be read or written |
| `changed` | the file was written |
| `formatter` | the names that ran, joined with `+`. On a failure, the one that failed |
| `error` | the reason, when `ok` is false |
| `skipped` | set with `ok` true when nothing ran: `no_formatter` or `too_large` |
| `filetype` | the file type, with `skipped` |

```lua
local format = require("rb.format")
local r = format.run("/home/me/proj/src/a.rs")
if not r.ok then
  rb.notify({ text = r.error, level = "warn" })
elseif r.changed then
  rb.notify({ text = "formatted with " .. r.formatter })
end
```

`run` follows the rules of the sections above: the file is written once,
after the whole chain worked, and only if it still holds what was read.
`format.builtin` is the table of built-in definitions and `format.filetype.detect(path)`
the file type of a path. Treat both as read only.

## Limits

- A formatted file differs from what the model wrote. A later `write_file` of
  the same path asks the model to read the file again first.
- The reminders component tells the model that a file it wrote changed on
  disk, so it reads the formatted version before it edits again.
- A directory added to the workspace in an earlier run of the session is
  known to `/format` only after `/add-dir` runs again.
- The hook gives all its formatters 24 seconds together, inside the hook's
  own 30. Each formatter's `timeout_ms` is cut to what is left, and one that
  finds no time left fails with `out of time`. The file is not touched when it
  does.
- A formatter never works on the file itself. A program that reads standard
  input gets the text. A program that rewrites a file gets a copy beside it
  (`.rbfmt-...`), and the copy is removed when it ends. The real file is
  written once, after the whole chain worked, by a temporary file and a
  rename.
- Before that write the file is read again. If it is no longer what the
  formatters started from (the model, you or another program wrote it
  meanwhile), nothing is written and the model gets a note. A write by someone
  in the instant between the read and the rename can still be lost.
- A link is followed: the file it points to is formatted and the link stays.
  The target must be somewhere the component may read and write.
- A program's output is read up to four times the file's size plus 64 KiB. A
  longer output fails the formatter and writes nothing.
- A plugin cannot set `rb.opt.format`. The component starts the programs it
  names with its own `process` capability, so only your files and a trusted
  project's may name them. A plugin that needs a formatter runs one with its
  own capability.
