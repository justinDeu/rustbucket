-- The dev-shell catalog: the commands auto mode's tier 0 runs with no
-- reviewer and no card, and the ones it leaves to the reviewer. Nobody
-- approves anything in these specs (`approve = "none"`), so a call that
-- still asks ends denied instead.

local DEV_ON = [[rb.opt.permissions = { modes = { auto = { allow = { dev_shell = true } } } }]]

local ALLOWED = {
  "cargo build --workspace",
  "cargo check",
  "cargo test",
  "cargo clippy --workspace --all-targets",
  "cargo fmt --check",
  "cargo doc --no-deps",
  "cargo run --bin rustbucket",
  "cargo nextest run",
  "just",
  "just test",
  "just --list",
  "npm test",
  "npm run build",
  "pnpm test",
  "pnpm run build",
  "yarn test",
  "yarn run build",
  "pytest",
  "pytest tests/test_x.py -q",
  "go build ./...",
  "go test ./...",
  "go vet ./...",
  "make",
  "make -j4 test",
  "pyright --version",
  "pyright --outputjson src",
  "docker ps",
  "docker ps -a",
  "docker images",
  "docker logs --tail 50 web",
  "docker inspect --format '{{.State.Status}}' web",
}

-- Everything here matches no entry, or hits an entry's deny_args/deny_text.
-- Each goes to the reviewer, which these specs never satisfy.
local DENIED = {
  -- No entry: other subcommands, or another program.
  "cargo install ripgrep",
  "cargo tree --locked",
  "cargo publish",
  "npm publish",
  "npm install",
  "npx prettier",
  "docker run hello-world",
  -- cargo: another manifest, another configuration, unstable options.
  "cargo build --config build.rustc=evil",
  "cargo check -Z unstable-options",
  "cargo check -Zunstable-options",
  "cargo test --manifest-path /tmp/other/Cargo.toml",
  -- just: another file, another directory, an arbitrary command.
  "just -f /tmp/x",
  "just --justfile /tmp/x build",
  "just --command 'echo hi'",
  "just -d /tmp build",
  -- npm / pnpm / yarn: re-rooted into another package.
  "npm run --prefix /tmp/other build",
  "pnpm test -C /tmp/other",
  "yarn run --cwd /tmp/other build",
  -- pytest: a plugin of the caller's choosing.
  "pytest -p evil",
  -- go: another directory, a program in place of the toolchain.
  "go test -C /tmp ./...",
  "go build -toolexec /tmp/evil ./...",
  "go build -toolexec=/tmp/evil ./...",
  "go vet -vettool /tmp/evil ./...",
  "go build -modfile /tmp/other/go.mod ./...",
  -- make: the narrowest entry of the catalog.
  "make -f /tmp/x",
  "make --file /tmp/x",
  "make --makefile /tmp/x",
  "make -C /tmp/other",
  "make --eval 'x=1'",
  -- A line is dev when every command of it is; `tee` is not.
  "cargo test | tee test.log",
}

local function fake_all()
  local ran = {}
  for _, program in ipairs({
    "cargo", "just", "npm", "pnpm", "yarn", "pytest", "go", "make",
    "pyright", "docker", "tee",
  }) do
    rb.test.process.fake(program, function(spec)
      ran[spec.command] = true
      return { code = 0, stdout = "" }
    end)
  end
  return ran
end

local function run(s, command)
  return s:turn("run " .. command, {
    { { tool = "shell", input = { command = command } } },
    { { text = "done" } },
  }, { approve = "none" })
end

describe("the dev-shell catalog", function()
  it("registers its entries, each tagged dev and naming a program", function()
    local s = rb.test.session()
    local n = s:eval([[
      local entries = require("rb.permissions.dev_shell").entries
      local count = 0
      for id, spec in pairs(entries) do
        assert(type(id) == "string" and id ~= "", "an entry has an id")
        assert(id:find("^command%.dev%-"), id .. " is named command.dev-<name>")
        assert(spec.match and spec.match.command and spec.match.command.program, id .. " names a program")
        assert(spec.match.command.plain, id .. " is a plain matcher")
        local tagged = {}
        for _, tag in ipairs(spec.tags) do tagged[tag] = true end
        assert(tagged["effect.dev"], id .. " is tagged effect.dev")
        assert(spec.tags[2]:find("^cmd%."), id .. " names its command")
        count = count + 1
      end
      return count
    ]])
    assert.equal(n, 25, "the catalog has 25 entries")
  end)

  it("registers every entry with the engine", function()
    local s = rb.test.session()
    local registered = {}
    for _, id in ipairs(s:classifiers()) do registered[id] = true end
    local ids = s:eval([[
      local out = {}
      for id in pairs(require("rb.permissions.dev_shell").entries) do out[#out + 1] = id end
      table.sort(out)
      return out
    ]])
    for _, id in ipairs(ids) do
      assert.truthy(registered[id], id .. " is in the engine's classifier list")
    end
  end)

  it("goes to the reviewer by default, which these specs never satisfy", function()
    local ran = fake_all()
    local s = rb.test.session({ mode = "auto" })
    local result = run(s, "cargo test")
    assert.equal(result.stop_reason, "denied", "cargo test is not tier 0 by default")
    assert.falsy(ran["cargo test"])
    local rules = s:eval("return rb.permissions.get_mode('auto'):clone().rules")
    for _, id in ipairs(rules) do
      assert.falsy(id == "rule.auto-allow-dev-shell")
    end
  end)

  it("takes a program list that replaces the set", function()
    local ran = fake_all()
    local s = rb.test.session({
      mode = "auto",
      init = [[rb.opt.permissions = { modes = { auto = { allow = { dev_shell = { "just" } } } } }]],
    })
    assert.equal(run(s, "just test").stop_reason, "end_turn")
    assert.equal(run(s, "cargo test").stop_reason, "denied")
    assert.truthy(ran["just test"])
    assert.falsy(ran["cargo test"])
  end)

  it("runs each entry in auto mode without asking once allow.dev_shell is on", function()
    local ran = fake_all()
    local s = rb.test.session({ mode = "auto", init = DEV_ON })
    for _, command in ipairs(ALLOWED) do
      local result = run(s, command)
      assert.equal(result.stop_reason, "end_turn", command .. " ran with no card")
      assert.truthy(ran[command], command .. " ran")
    end
  end)

  it("leaves the rest for the reviewer", function()
    local ran = fake_all()
    local s = rb.test.session({ mode = "auto", init = DEV_ON })
    for _, command in ipairs(DENIED) do
      local result = run(s, command)
      assert.equal(result.tool_results[1].is_error, true, command .. " did not run")
      assert.equal(result.stop_reason, "denied", command .. " still asks")
      assert.falsy(ran[command], command .. " never started")
    end
  end)

  it("tags a line only when every command of it is dev", function()
    local ran = fake_all()
    local s = rb.test.session({ mode = "auto", init = DEV_ON })

    local both = run(s, "cargo build && cargo test")
    assert.equal(both.stop_reason, "end_turn", "two dev commands chain")

    local mixed = run(s, "cargo build && git push")
    assert.equal(mixed.tool_results[1].is_error, true, "a git push is not dev")
    assert.falsy(ran["cargo build && git push"], "the line never started")
  end)

  it("judges a dev command where it runs", function()
    fake_all()
    local s = rb.test.session({ mode = "auto", init = DEV_ON, files = { ["sub/lib.rs"] = "" } })

    local inside = run(s, "cd sub && cargo build")
    assert.equal(inside.stop_reason, "end_turn", "a cd inside the workspace runs the rest there")

    local outside = run(s, "cd /tmp && cargo build")
    assert.equal(outside.tool_results[1].is_error, true, "a build under /tmp is not classified")
    assert.equal(outside.stop_reason, "denied")
  end)

  it("asks in regular mode and denies in plan mode", function()
    fake_all()
    local regular = rb.test.session({ mode = "regular" })
    local asked = run(regular, "cargo build")
    assert.equal(asked.tool_results[1].is_error, true, "regular mode asks before every shell call")
    assert.equal(asked.stop_reason, "denied")

    local plan = rb.test.session({ mode = "plan" })
    local denied = run(plan, "cargo build")
    assert.equal(denied.tool_results[1].is_error, true, "plan mode runs no dev command")
  end)

  it("stays out of the read-only catalog", function()
    local s = rb.test.session()
    local read_only = s:eval([[
      local entries = require("rb.permissions.read_only_shell").entries
      for _, spec in pairs(entries) do
        for _, tag in ipairs(spec.tags) do
          assert(tag ~= "effect.dev", "the read-only catalog emits no effect.dev")
        end
      end
      return true
    ]])
    assert.truthy(read_only)
  end)
end)
