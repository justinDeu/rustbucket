# git

A way to read your repository's diff, and a place for commit guidance. This is
an optional plugin that ships in `plugins/`. It is off until a spec names it:
`rb.plugins.setup({ spec = { "git" } })`. It has two halves. The session half
runs `git diff`. The UI half draws the result.

The state of the repository in the status line, the branch, the changes and
the commits ahead and behind, is not part of this plugin: the daemon reads it
for every session, and the default status line shows it (`ui.md`, "The git
segment"). The options `segment` and `refresh_interval_ms` and the payload
`state.plugins.git.status` this plugin once had are gone; a UI that read the
payload reads `state.status.git` now.

## /diff

`/diff` shows what you have not committed: the work tree against `HEAD`, as
`git diff --stat --patch HEAD`, or against the index in a repository with no
commit yet. Your words replace that. `/diff --staged` shows what is staged,
`/diff main...` what a branch added, `/diff -- src` one path.

The TUI opens the diff in a box, with the stat first and the patch colored
like the diff cards of the transcript. The keys:

| Keys | Do |
|---|---|
| `j`, `down`, `k`, `up` | scroll a line |
| `space`, `page-down`, `b`, `page-up` | scroll a page |
| `ctrl-d`, `ctrl-u` | scroll half a page |
| `g`, `home`, `G`, `end` | go to the top or the bottom |
| `q`, `esc` | close |

`/diff` runs at once, also while the model works. A diff with nothing to show
says `No changes.` as a toast.

A headless client runs the same command through `RunCommand`, as `git:diff`
or `diff`. `rustbucket run "/diff --staged"` prints the text. Untracked files are
not part of `git diff`, so they are not part of this.

What `/diff` passes to git:

- `core.fsmonitor` is off, and the run uses `--no-ext-diff` and `--no-textconv`,
  so a repository's config cannot start a program through a diff.
- The options that write a file or start a program are refused, whatever
  abbreviation git would accept for them: `--output`, `--ext-diff`,
  `--textconv` and `--open-files-in-pager`. The reply says which.
- Control characters in the output (a file's own escape sequence) and bytes
  that are no UTF-8 text become `�`, a tab stays, and a carriage return before
  a line end is dropped.
- A diff over `diff_max_bytes` is cut at a line end. The box and the headless
  reply say so.

## Commit guidance

With `commit_guidance` set, the plugin adds the system prompt section
`git.commit_guidance` to the `context` band. Its text is the option as you wrote
it, trimmed. The model reads it in the frame every plugin section has:

```
<plugin-section plugin="git" id="git.commit_guidance">
End every commit message with this line:
Co-Authored-By: Someone <someone@example.org>
</plugin-section>
```

This is the place for commit trailers and pull request footers. The core ships
none. The option adds nothing to a request when it is unset, and the section
shows in `/prompt` when it is set. The status of the repository is not put in a
note: the environment block names the branch, and a stored status would go
stale within the turn.

## Options

Set in the plugin's spec entry, `{ "git", opts = { ... } }` in
`rb.plugins.setup`. Every VM reads the same options.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `commit_guidance` | string | unset | the text of the commit guidance section. Unset or blank adds none |
| `diff_max_bytes` | integer | `200000` | the most `/diff` shows. 1024 to 4194304 |

## Modules

`git.diff` returns the argument check, the argument list of the git run, and
the text cleaning and cutting. `git.ui` returns the rows of a diff and the
box.
