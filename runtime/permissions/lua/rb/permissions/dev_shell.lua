-- Catalog of development shell commands: builds, tests and the checks that
-- run them.
--
-- A command tagged `effect.dev` is allowed by auto mode's tier 0
-- (`rule.auto-allow-dev-shell`) with no reviewer and no card. `plan` mode
-- does not run them: they write, so only `effect.read_only` applies there.
-- `regular` mode asks before every shell call, as before. Like the read-only
-- catalog this is an allowlist: a command is `effect.dev` because an entry
-- here says so, never because nothing says otherwise.
--
-- What the catalog holds and leaves out:
--
--   * Of the inspection tools, `pyright` (with a flag allowlist) and
--     `docker ps`, `docker images`, `docker logs` and `docker inspect` are
--     here. The rest of the read-only set is in `read_only_shell.lua`.
--   * `git push`, installs, curl, `npm publish` and `rm -rf` have no entry.
--     Those stay tier 1: the reviewer judges them, never a rule.
--   * Every entry is a plain matcher: the subcommand is matched as the
--     leading argument (so global options that redirect the tool never
--     match), and the options that change what the tool runs or where are
--     denied by name.
--
-- `make` is included the narrowest way: only a plain `make` with no makefile
-- switch (`-f`, `--file`, `--makefile`), no directory switch (`-C`,
-- `--directory`) and no `--eval` carries the tag.
--
-- What every entry shares with the read-only catalog: Rust offers a command
-- for matching only when each word is literal (no substitution, expansion or
-- redirection), a line of several commands is tagged with what every command
-- of it is tagged (`cargo test && just check` is dev, `cargo test | tee log`
-- is not, `tee` being neither), and a line that runs somewhere else through
-- a leading `cd <dir> &&` or a `workdir` argument is judged there — inside
-- the workspace roots only, so a build that runs under another repository's
-- config is never tagged.
--
-- The entries were checked against cargo 1.93, just 1.49, npm 11, pnpm 10,
-- yarn 1.22, pytest 8, go 1.25 and GNU make 4.4. Extend or override the
-- catalog from init.lua with rb.permissions.register_classifier({ ... }), or
-- drop an entry with rb.permissions.disable("command.dev-<name>").

local function copy_into(target, source)
  for key, value in pairs(source or {}) do
    target[key] = value
  end
  return target
end

-- Register `program` as a development command. `spec` adds matcher fields:
-- `args` (the required leading arguments), `deny_args`, `deny_text`,
-- `allow_args`, `allow_positional`. `id` and `tag` default to the program
-- name.
local entries = {}

local function dev(program, spec, id, tag)
  local command = copy_into({ program = program, plain = true, allow_extra_args = true }, spec)
  local entry = {
    id = "command.dev-" .. (id or program),
    match = { command = command },
    tags = { "effect.dev", "cmd." .. (tag or id or program) },
  }
  rb.permissions.register_classifier(entry)
  entries[entry.id] = entry
end

-- ── cargo ───────────────────────────────────────────────────────────────────
-- Building, checking and testing run the repository's own code (build
-- scripts, test binaries, proc macros): that is what a dev command is. What
-- stays out: the flags that point cargo at another project or its
-- configuration (`--manifest-path`, `--config`), the unstable `-Z` options
-- (`-Z build-std` and friends run chosen toolchain components), and every
-- subcommand with no entry (`cargo install` runs a crate's build scripts
-- from the network, `cargo publish` leaves the machine, `cargo clean`,
-- `cargo tree`, `cargo metadata`...), which the reviewer sees.
local cargo = { "-Z", "--config", "--manifest-path" }

for _, sub in ipairs({ "build", "check", "test", "clippy", "fmt", "doc", "run" }) do
  dev("cargo", { args = { sub }, deny_args = cargo }, "cargo-" .. sub, "cargo." .. sub)
end

dev("cargo", { args = { "nextest", "run" }, deny_args = cargo }, "cargo-nextest-run", "cargo.nextest.run")

-- ── just ────────────────────────────────────────────────────────────────────
-- Any recipe of the project's own justfile, including the bare `just` that
-- runs the first one. Denied: the flags that take a different file
-- (`-f`/`--justfile`), a different directory (`-d`/`--working-directory`),
-- the home justfile (`-g`/`--global-justfile`), an arbitrary shell command
-- (`-c`/`--command`, which runs with the justfile's `.env` loaded) and a
-- changed recipe interpreter (`--shell`, `--shell-arg`, `--shell-command`).
dev("just", {
  deny_args = {
    "-f", "--justfile",
    "-d", "--working-directory",
    "-c", "--command",
    "-g", "--global-justfile",
    "--shell", "--shell-arg", "--shell-command",
  },
})

-- ── npm / pnpm / yarn ───────────────────────────────────────────────────────
-- `test` and `run` run the scripts the project's own package manifest names.
-- The flags that re-root the run into another package (`--prefix`, pnpm's
-- `-C`/`--dir`, yarn's `--cwd`) are denied. Every other subcommand has no
-- entry: `npm install` and friends write outside the workspace and fetch
-- from the network, `npm publish` leaves the machine, `npx` runs a package
-- of its choosing — the reviewer sees them.
local npm = { "--prefix" }
local pnpm = { "-C", "--dir", "--prefix" }
local yarn = { "--cwd" }

dev("npm", { args = { "test" }, deny_args = npm }, "npm-test", "npm.test")
dev("npm", { args = { "run" }, deny_args = npm }, "npm-run", "npm.run")
dev("pnpm", { args = { "test" }, deny_args = pnpm }, "pnpm-test", "pnpm.test")
dev("pnpm", { args = { "run" }, deny_args = pnpm }, "pnpm-run", "pnpm.run")
dev("yarn", { args = { "test" }, deny_args = yarn }, "yarn-test", "yarn.test")
dev("yarn", { args = { "run" }, deny_args = yarn }, "yarn-run", "yarn.run")

-- ── pytest ──────────────────────────────────────────────────────────────────
-- `-p`/`--plugin` imports a module of the caller's choosing; everything else
-- a plain pytest invocation does runs the project's own tests. The paths it
-- is given are not read by this layer: a command is judged as a command.
dev("pytest", { deny_args = { "-p", "--plugin" } })

-- ── go ──────────────────────────────────────────────────────────────────────
-- `build`, `test` and `vet`. Denied, as text so the `=value` spelling is
-- caught too: `-C` (run in another directory), `-exec` (run test binaries
-- through a chosen program), `-toolexec` (run the toolchain through one),
-- `-vettool` (a chosen vet binary) and `-modfile`/`-overlay` (build from
-- another module file or substituted sources).
local go = {
  deny_args = { "-C" },
  deny_text = { "-exec", "-toolexec", "-vettool", "-modfile", "-overlay" },
}

for _, sub in ipairs({ "build", "test", "vet" }) do
  dev("go", go, "go-" .. sub, "go." .. sub)
end

-- ── make ────────────────────────────────────────────────────────────────────
-- See the header: the narrowest form, no makefile switch (`-f`, `--file`,
-- `--makefile`), no directory switch (`-C`, `--directory`) and no `--eval`,
-- which splices makefile syntax — and so `$(shell ...)` — into the run.
dev("make", {
  deny_args = { "-f", "--file", "--makefile", "-C", "--directory", "--eval" },
})

-- ── pyright ─────────────────────────────────────────────────────────────────
-- The flags below are allowed, positionals are files and directories, and
-- anything else refuses — `--watch`/`-w` and `--createstub`, which writes
-- stubs, included.
dev("pyright", {
  allow_positional = true,
  allow_args = {
    "--outputjson",
    "--project*", "-p*",
    "--pythonversion*", "--pythonplatform*",
    "--typeshedpath*", "--venvpath*",
    "--level*", "--stats", "--verbose", "--version",
    "--dependencies", "--warnings",
  },
})

-- ── docker ──────────────────────────────────────────────────────────────────
-- The four read-only queries: `docker ps`
-- and `docker images` with any arguments, `docker logs` and
-- `docker inspect` with their display flags. Anything that changes
-- containers has no entry and the reviewer sees it.
dev("docker", { args = { "ps" } }, "docker-ps", "docker.ps")
dev("docker", { args = { "images" } }, "docker-images", "docker.images")
dev("docker", {
  args = { "logs" },
  allow_positional = true,
  allow_args = {
    "--follow", "-f", "--tail*", "-n*",
    "--timestamps", "-t", "--since*", "--until*", "--details",
  },
}, "docker-logs", "docker.logs")
dev("docker", {
  args = { "inspect" },
  allow_positional = true,
  allow_args = { "--format*", "-f*", "--type*", "--size", "-s" },
}, "docker-inspect", "docker.inspect")

-- The classifiers this module registered, by id, so a plugin that allows a
-- dev set in another mode can reuse the catalog without a copy.
return { entries = entries }
