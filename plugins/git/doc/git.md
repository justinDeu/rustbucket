# git

The state of your repository, and a way to read its diff. This is an optional
plugin that ships in `plugins/`. It is off until a spec names it:
`rb.plugins.setup({ spec = { "git" } })`. It has two halves. The session half
runs `git` and sends the result to the UI. The UI half draws it. It depends on
`ui`, whose `default` statusline it puts a segment into.

## The status line

The segment `git` sits after the working directory in the left group. It reads
`main ↑2 ↓1 ●3 +1 ?2 !1`:

| Mark | Counts |
|---|---|
| `↑N` | commits ahead of the upstream |
| `↓N` | commits behind it |
| `●N` | files with changes in the work tree |
| `+N` | files with changes staged |
| `?N` | untracked files |
| `!N` | files in conflict |

A count of zero is left out. A file changed in the index and in the work tree
counts under both `+` and `●`. A detached head shows as `@1bce100`, the short
commit. A branch name longer than 28 cells is cut with `…`. The text is dim
while the tree is clean, warm while it has changes, and red while a file is in
conflict. Outside a repository the segment is hidden.

The session half runs

```
git -c core.fsmonitor=false --no-optional-locks status --porcelain=v2 --branch
```

in the session's directory when the session opens or resumes, when a turn ends,
when a tool result lands (so the marks follow the edits of a long turn), and
when the UI asks. The UI asks when the terminal gets focus back, which is when a
`git checkout` in another terminal has most likely happened. A child agent
starts no run of its own.

- A session reads at most once per `refresh_interval_ms`. A request that comes
  during the wait is answered by one more read after it, so the last change is
  never left unseen.
- The run never holds a turn. It happens in a task of the session.
- `core.fsmonitor=false` and `--no-optional-locks` keep a repository's own
  config from running a program through a background read, and keep the read
  from taking the index lock a commit may want. A repository that relies on
  the file system monitor reads a little slower.
- A git that cannot run, or runs past 5 seconds, leaves the last status on
  screen.

A UI half that has a status shows it from `state.plugins.git.status`: a table
with `repo`, and for a repository `branch` (absent on a detached head),
`detached`, `commit`, `upstream`, `ahead`, `behind`, `staged`, `unstaged`,
`untracked` and `conflicts`. Outside a repository it is `{ repo = false }`.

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
| `segment` | boolean | `true` | add the segment to the `default` status line |
| `commit_guidance` | string | unset | the text of the commit guidance section. Unset or blank adds none |
| `diff_max_bytes` | integer | `200000` | the most `/diff` shows. 1024 to 4194304 |
| `refresh_interval_ms` | integer | `2000` | the least time between two reads of the status for one session. 0 to 60000 |

## Your own statusline

A `statusline` panel that your `init.lua` replaces draws its own line, and the
default composition never shows. Set `segment = false` and place the segment by
id:

```lua
rb.plugins.setup({ spec = { { "git", opts = { segment = false } } } })
rb.ui.panel.replace("statusline", {
  render = function(ctx)
    local git = rb.ui.statusline.segment_render("git", ctx.state)
    return { kind = "line", spans = { { text = git and git.text or "", style = git and git.style } } }
  end,
})
```

## Modules

`git.status` returns `parse(output)` for the porcelain output, `none()`,
and `same(a, b)`. `git.diff` returns the argument check, the argument list
of the git run, and the text cleaning and cutting. `git.ui` returns the
segment, the rows of a diff and the box.
