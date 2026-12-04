-- Catalog of shell commands known to be read-only.
--
-- A command tagged `effect.read_only` is the only kind of shell command `plan`
-- mode runs. `regular` mode ignores the tag and asks before every shell call.
-- The catalog is an allowlist: a command is read-only because an entry here
-- says so, never because nothing says otherwise.
--
-- "Read-only" means the command
--   * creates, changes or deletes no file, apart from caches a tool keeps for
--     itself (git refreshing its index, cargo's registry cache);
--   * runs no program of the caller's choosing;
--   * changes no system or repository state.
-- It does not mean the command cannot read a sensitive file. Scoping reads to
-- the workspace is not this layer's job: plan mode runs `cat /etc/passwd`
-- (see AGENTS.md).
--
-- How entries stay honest:
--   * Every entry is a `plain` matcher. Rust lexes the command line and only
--     offers a command for matching when each word is literal text: no
--     command substitution, no parameter or brace expansion, no redirection
--     to a file, no background job. Quotes are removed first, so
--     `find . '-delete'` is seen as `-delete`.
--   * A line of several commands (`git log | head`) is read-only when every
--     command in it is. `xargs`, `tee`, `sed`, `awk`, `sh` and friends have
--     no entry, so a pipeline into them is not read-only. A line that opens
--     with `cd <dir> && rest`, or a call whose `workdir` names a directory,
--     is judged where it runs (below), so `cd crates/x && git log` is
--     read-only when `git log` is and the directory is inside the
--     workspace's roots.
--   * A program whose every option is harmless takes any arguments (`ls`,
--     `cat`). A program with a few dangerous options lists them in
--     `deny_args` (`sort -o`). A program that is dangerous by default lists
--     what is safe in `allow_args` (`find`, `git branch`). Argument filters
--     refuse unquoted globs, which could expand to a denied option.
--   * `git` matches on the subcommand as the first argument, so global
--     options that redirect it (`git -c`, `git -C`) never match. `cargo` has no
--     entry.
--   * A shell call whose `workdir` or leading `cd` names a directory outside
--     the workspace's roots is not classified at all (Rust only re-roots a
--     request the roots cover, and never runs the classifiers for a request
--     tagged `shell.workdir` without one). It would run the commands under
--     another directory's repository config.
--   * Some options hide in a value, where `deny_args` cannot see them
--     (`git log --format=%G?` runs gpg). `deny_text` refuses any argument that
--     contains the text.
--
-- What no argument filter can see is the same for every git entry: git runs
-- what the repository itself names. That is `diff.external`, textconv and
-- filter drivers and `core.fsmonitor` from its config or attributes, the
-- `post-index-change` hook `git status` runs when it writes the refreshed
-- index, `gpg` for a signature, and the remote of a partial clone, which git
-- contacts to fetch a missing object (`git show`, `git log -p`, `git blame`,
-- `git grep` and `git cat-file` can all trigger it, and the fetch writes a
-- pack). A mode that sets `repo_programs = false`, as `plan` does, starts
-- every process with those turned off (`rb_tools::git_guard`), and so does a
-- call the catalog proved read-only in a mode that leaves them on: the
-- allow carries it. A line that reaches outside the workspace's roots is
-- never classified, so it never gains that confidence.
--
-- The entries were checked against GNU coreutils, findutils and grep, git
-- 2.55, ripgrep 14, fd and jq 1.8. Extend or override the catalog
-- from init.lua with rb.permissions.register_classifier({ ... }), or drop an entry with
-- rb.permissions.disable("command.ro-<name>").

local function copy_into(target, source)
  for key, value in pairs(source or {}) do
    target[key] = value
  end
  return target
end

local function concat(first, second)
  local out = {}
  for _, value in ipairs(first) do
    out[#out + 1] = value
  end
  for _, value in ipairs(second) do
    out[#out + 1] = value
  end
  return out
end

-- Register `program` as read-only. `spec` adds matcher fields: `args` (the
-- required leading arguments), `deny_args`, `allow_args`, `allow_positional`,
-- `require_args`, or `allow_extra_args = false`. `id` and `tag` default to
-- the program name.
local entries = {}

local function read_only(program, spec, id, tag)
  local command = copy_into({ program = program, plain = true, allow_extra_args = true }, spec)
  local entry = {
    id = "command.ro-" .. (id or program),
    match = { command = command },
    tags = { "effect.read_only", "cmd." .. (tag or id or program) },
  }
  rb.permissions.register_classifier(entry)
  entries[entry.id] = entry
end

-- ── File listing / inspection ──────────────────────────────────────────────

for _, program in ipairs({
  "ls", "pwd", "stat", "cat", "head", "tail",
  "basename", "dirname", "realpath", "readlink",
}) do
  read_only(program)
end

-- `--files0-from=FILE` reads the names to count from FILE.
read_only("wc", { deny_args = { "--files0-from" } })
read_only("du", { deny_args = { "--files0-from" } })

-- `--sync` calls sync(2) before it reads the usage.
read_only("df", { deny_args = { "--sync" } })

-- `-C` compiles a magic file and writes it next to the source; `-z` and `-Z`
-- run decompression programs.
-- `-m` loads a magic file and `-f` reads the names to examine from a file.
read_only("file", {
  deny_args = {
    "-C", "--compile", "-z", "--uncompress", "-Z", "--uncompress-noreport",
    "-m", "--magic-file", "-f", "--files-from",
  },
})

-- `-o` writes the listing to a file; `-R` reruns tree in each directory with
-- `-o 00Tree.html`.
read_only("tree", { deny_args = { "-o", "-R", "--output" } })

-- ── Text processing (the read side of a pipeline) ──────────────────────────
-- None of these can write a file or run a program. `sed` and `awk` can do
-- both from inside their scripts, so they are left out entirely.

for _, program in ipairs({ "cut", "tr", "nl", "column", "cmp", "comm" }) do
  read_only(program)
end

-- A jq program can `import` and `include` modules (any `.json` or `.jq` file
-- under a search path it names), read the process environment (`env`,
-- `$ENV`) and the name of its input. The options load libraries, files and
-- program files, and `--args` turns later words into positional values.
-- Program text is one argument, so a substring list is the only filter that
-- sees it; it over-matches (`.environment`), which only costs a prompt.
read_only("jq", {
  deny_args = {
    "-L", "--library-path", "--rawfile", "--slurpfile", "--args", "--jsonargs",
    "-f", "--from-file",
  },
  deny_text = {
    "import", "include", "env", "ENV", "input_filename", "$__loc__", "$__prog",
    "modulemeta", "get_search_list",
  },
})

-- `-l` pipes the output through `pr`.
-- Directory operands and `-r`/`-N` make diff print files nobody named, so the
-- engine walks a directory operand like a recursive search (`recursion()`),
-- and the recursing options are refused here.
read_only("diff", {
  deny_args = {
    "-l", "--paginate", "-r", "--recursive", "-N", "--new-file",
    "--unidirectional-new-file", "--from-file", "--to-file",
  },
})

for _, program in ipairs({ "md5sum", "sha1sum", "sha256sum", "sha512sum", "b2sum", "cksum" }) do
  read_only(program)
end

read_only("sort", {
  deny_args = {
    "-o", "--output", "--compress-program", "-T", "--temporary-directory",
    "--files0-from",
  },
})

-- `uniq INPUT OUTPUT` writes OUTPUT, so only options are accepted and it
-- reads standard input.
read_only("uniq", { allow_args = { "-*" } })

-- ── Search ─────────────────────────────────────────────────────────────────

-- `-f FILE` reads the patterns from a file, and a short option's value may be
-- glued on (`-f/etc/shadow`), where no path check looks. `-d recurse` and
-- `--directories=recurse` (any abbreviation, `-drec`) walk a tree like `-r`.
for _, program in ipairs({ "grep", "egrep", "fgrep" }) do
  read_only(program, { deny_args = { "-f", "--file", "-d", "--directories" } })
end

-- `--pre` and `--hostname-bin` run a program; `-z` runs decompressors. Globs
-- and ignore files override what rg skips (`-g '.e*'`, `!.env` in an
-- `.ignore`), and `--type-add` can name files by pattern.
read_only("rg", {
  deny_args = {
    "--pre", "--hostname-bin", "--search-zip", "-z", "-f", "--file",
    "-g", "--glob", "--iglob", "--ignore-file", "--type-add",
  },
})

-- `-l` is `--exec-batch ls -l`.
read_only("fd", {
  deny_args = {
    "-x", "-X", "--exec", "--exec-batch", "-l", "--list-details",
    "-g", "--glob", "--ignore-file",
  },
})

-- find deletes (`-delete`), runs programs (`-exec`, `-execdir`, `-ok`,
-- `-okdir`) and writes files (`-fprint`, `-fprint0`, `-fprintf`, `-fls`), and
-- other implementations add more (`-rm` in bfs). Listing what is safe keeps
-- every one of those out, including the ones not known yet. Operands (paths,
-- patterns, sizes) pass; anything starting with `-` must be listed. The
-- `-0*` to `-9*` entries are negative numbers such as `-mtime -7`.
read_only("find", {
  allow_positional = true,
  allow_args = {
    "-H", "-L", "-P", "-O0", "-O1", "-O2", "-O3", "--help", "--version",
    "-a", "-and", "-o", "-or", "-not",
    "-daystart", "-follow", "-nowarn", "-warn", "-regextype",
    "-depth", "-maxdepth", "-mindepth", "-mount", "-noleaf", "-xdev",
    "-ignore_readdir_race", "-noignore_readdir_race",
    "-amin", "-anewer", "-atime", "-cmin", "-cnewer", "-context", "-ctime", "-empty",
    "-executable", "-false", "-fstype", "-gid", "-group", "-ilname", "-iname", "-inum",
    "-ipath", "-iregex", "-iwholename", "-links", "-lname", "-mmin", "-mtime", "-name",
    "-newer*", "-nogroup", "-nouser", "-path", "-perm", "-readable", "-regex", "-samefile",
    "-size", "-true", "-type", "-uid", "-used", "-user", "-wholename", "-writable", "-xtype",
    "-ls", "-print", "-print0", "-printf", "-prune", "-quit",
    "-0*", "-1*", "-2*", "-3*", "-4*", "-5*", "-6*", "-7*", "-8*", "-9*",
  },
})

-- ── Shell builtins that only inspect ───────────────────────────────────────
-- `-v NAME` evaluates NAME as an arithmetic subscript, so a quoted
-- `'x[$(cmd)]'` runs cmd.

read_only("test", { deny_args = { "-v" } })
read_only("[", { deny_args = { "-v" } }, "test-bracket")

-- ── Identity / system info ─────────────────────────────────────────────────

for _, program in ipairs({ "whoami", "id", "uname", "which" }) do
  read_only(program)
end

-- `date -s` and `date MMDDhhmm` set the clock: only display options and a
-- `+FORMAT` are accepted.
read_only("date", {
  allow_args = {
    "+*", "-u", "--utc", "--universal", "-R", "--rfc-email",
    "-I*", "--iso-8601", "--iso-8601=*", "--rfc-3339=*",
    "--date=*", "--reference=*",
  },
})

-- `hostname NAME` and `hostname -F FILE` set the host name. Every display
-- option resolves the name through DNS, which opens a connection: `-f`, `-i`,
-- `-I`, `-A` and `-d` always, `-s` in the net-tools implementation. Only the
-- bare command, which asks the kernel, is read-only.
read_only("hostname", { allow_args = { "--help", "--version" } })

-- ── Toolchain version probes ───────────────────────────────────────────────
-- There are none. A tracked file picks the program that runs: rustup follows
-- rust-toolchain.toml, cargo runs the rustc wrapper .cargo/config.toml names,
-- and version managers (volta, pyenv, asdf, mise) follow package.json,
-- .python-version or .tool-versions and may download what they find. Even
-- `cargo metadata --locked` runs repository-chosen code, so `cargo`, `rustc`,
-- `node` and `python` have no entry.

-- ── Git read-only subcommands ──────────────────────────────────────────────
-- Each is registered twice: as `git <sub>` and as `git --no-pager <sub>`
-- (id suffix `.no-pager`). `--no-pager` is the one global option that cannot
-- change what git runs.

local function git(id, sub, spec, tag)
  for _, no_pager in ipairs({ false, true }) do
    local args = {}
    if no_pager then
      args[1] = "--no-pager"
    end
    for _, word in ipairs(sub) do
      args[#args + 1] = word
    end
    read_only(
      "git",
      copy_into({ args = args }, spec),
      "git-" .. id .. (no_pager and ".no-pager" or ""),
      "git." .. (tag or id)
    )
  end
end

-- Any git command that prints a diff takes `--output=<file>`.
local no_output_file = { deny_args = { "--output" }, deny_text = { "--recurse-submodules" } }
-- Signature checks run gpg, gpgsm or ssh-keygen, and gpg writes `~/.gnupg`
-- and may start keyboxd or dirmngr, which contacts a keyserver. A log-style
-- command checks one for `--show-signature` or any `%G` placeholder of a
-- `--format` or `--pretty` value, `%G?` and `%GS` included. A placeholder
-- takes one optional modifier after the percent sign (`%+GS`, `%-GK`,
-- `% GG`) and checks the signature all the same.
local log_style = {
  deny_args = { "--output", "--show-signature" },
  deny_text = { "%G", "%+G", "%-G", "% G", "--recurse-submodules" },
}
-- `--recurse-submodules` runs the command in each submodule, whose own
-- config the guard never read.
local no_recurse = { deny_text = { "--recurse-submodules" } }
-- A ref listing checks one for the `signature` atom, as a `--format`
-- placeholder (`%(signature:grade)`, `%(*signature)`) or as a `--sort` key.
local ref_style = { deny_text = { "signature" } }
local exact = { allow_extra_args = false }

git("status", { "status" }, no_recurse)
git("log", { "log" }, log_style)
git("diff", { "diff" }, { deny_args = { "--output", "--no-index" }, deny_text = { "--recurse-submodules" } })
git("show", { "show" }, log_style)
git("diff-tree", { "diff-tree" }, log_style)
-- `-S` reads a file of revisions, and its value may be glued on.
git("blame", { "blame" }, { deny_args = { "--output", "-S" }, deny_text = no_output_file.deny_text })
git("rev-parse", { "rev-parse" })
git("rev-list", { "rev-list" }, log_style)
git("ls-files", { "ls-files" }, no_recurse)
git("ls-tree", { "ls-tree" }, no_recurse)
git("cat-file", { "cat-file" })
git("describe", { "describe" })
git("merge-base", { "merge-base" })
git("show-ref", { "show-ref" })
git("for-each-ref", { "for-each-ref" }, ref_style)
git("shortlog", { "shortlog" }, log_style)
git("name-rev", { "name-rev" })
git("version", { "--version" }, exact)

-- `-O` opens the matching files in a pager program of the caller's choice.
git("grep", { "grep" }, { deny_args = { "-O", "--open-files-in-pager" }, deny_text = { "--recurse-submodules" } })

-- Subcommands that also create, rename or delete: only their listing forms.
git("stash-list", { "stash", "list" }, log_style, "stash.list")
-- `-u` and `--include-untracked` show the stash's untracked files.
git("stash-show", { "stash", "show" }, {
  deny_args = { "--output", "--show-signature", "-u", "--include-untracked", "--only-untracked" },
  deny_text = log_style.deny_text,
}, "stash.show")
git("worktree-list", { "worktree", "list" }, nil, "worktree.list")
git("reflog", { "reflog" }, exact)
git("reflog-show", { "reflog", "show" }, log_style, "reflog.show")

-- A branch or tag name as an operand creates it, so no operand is accepted.
local ref_listing = {
  "-l", "--list", "-i", "--ignore-case", "--omit-empty",
  "--color", "--color=*", "--no-color", "--column", "--column=*", "--no-column",
  "--sort=*", "--format=*", "--contains=*", "--no-contains=*",
  "--merged", "--merged=*", "--no-merged", "--no-merged=*", "--points-at=*",
}
git("branch", { "branch" }, {
  deny_text = ref_style.deny_text,
  allow_args = concat(ref_listing, {
    "-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--show-current",
    "--abbrev=*", "--no-abbrev",
  }),
})
git("tag", { "tag" }, {
  deny_text = ref_style.deny_text,
  allow_args = concat(ref_listing, { "-n*" }),
})

-- `git remote add|remove|rename|set-url|prune|update` all write. `show`
-- without `-n` contacts the remote.
git("remote", { "remote" }, { allow_args = { "-v", "--verbose" } })
git("remote-get-url", { "remote", "get-url" }, nil, "remote.get-url")
git("remote-show", { "remote", "show", "-n" }, nil, "remote.show")

-- Reading config. git refuses to combine two actions, but the write actions
-- are denied here as well.
local config_read = {
  deny_args = {
    "--add", "--replace-all", "--unset", "--unset-all",
    "--rename-section", "--remove-section", "--edit", "-e",
    -- Another file or blob than the repository's own configuration.
    "-f", "--file", "--blob",
  },
}
git("config-get", { "config", "--get" }, config_read, "config.get")
git("config-get-all", { "config", "--get-all" }, config_read, "config.get")
git("config-get-regexp", { "config", "--get-regexp" }, config_read, "config.get")
git("config-list", { "config", "--list" }, config_read, "config.list")
git("config-l", { "config", "-l" }, config_read, "config.list")
git("config-get-sub", { "config", "get" }, config_read, "config.get")
git("config-list-sub", { "config", "list" }, config_read, "config.list")

-- The classifiers this module registered, by id, so a plugin that allows a small
-- read-only set in another mode can reuse the catalog without a copy.
return { entries = entries }
