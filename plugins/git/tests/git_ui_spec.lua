-- The UI half: the segment, the diff modal and the refresh on focus.

local function status(fields)
  local out = {
    repo = true,
    detached = false,
    ahead = 0,
    behind = 0,
    staged = 0,
    unstaged = 0,
    untracked = 0,
    conflicts = 0,
  }
  for key, value in pairs(fields or {}) do
    out[key] = value
  end
  return out
end

local function with_status(fields)
  return { plugins = { git = { status = fields } } }
end

local function ui(opts)
  local spec = { size = { width = 140, height = 40 } }
  for key, value in pairs(opts or {}) do
    spec[key] = value
  end
  return rb.test.ui(spec)
end

local function joined(rows)
  return table.concat(rows, "\n")
end

-- The segment as the default line would draw it: text and style.
local function segment(u, fields)
  return u:eval(string.format(
    "return rb.ui.statusline.segment_render('git', rb.json.decode(%q))",
    rb.json.encode(with_status(fields))
  ))
end

describe("the statusline segment", function()
  it("shows the branch with the distance from the upstream and the file counts", function()
    local u = ui()
    local seg = segment(u, status({ branch = "main", ahead = 2, unstaged = 3, staged = 1 }))
    assert.equal(seg.text, "main ↑2 ●3 +1")
  end)

  it("spells every count in a fixed order and leaves zeros out", function()
    local u = ui()
    local seg = segment(
      u,
      status({ branch = "f/status", ahead = 1, behind = 2, unstaged = 3, staged = 4, untracked = 5, conflicts = 6 })
    )
    assert.equal(seg.text, "f/status ↑1 ↓2 ●3 +4 ?5 !6")
    assert.equal(segment(u, status({ branch = "main" })).text, "main")
  end)

  it("names a detached head by its commit", function()
    local u = ui()
    assert.equal(segment(u, status({ detached = true, commit = "1bce100" })).text, "@1bce100")
  end)

  it("names a repository with no commit by its branch", function()
    local u = ui()
    assert.equal(segment(u, status({ branch = "main", untracked = 1 })).text, "main ?1")
  end)

  it("cuts a long branch name to 28 cells on a character boundary", function()
    local u = ui()
    local seg = segment(u, status({ branch = "feature/" .. string.rep("é", 40) }))
    assert.equal(utf8.len(seg.text), 28)
    assert.equal(seg.text:sub(-3), "…")
  end)

  it("is cool for a clean tree, warm for a dirty one and red for a conflict", function()
    local u = ui()
    -- Every segment rides its `ui.statusline.seg.<id>` base group, stacked
    -- under the style its render picked.
    local base = "+ui.statusline.seg.git"
    assert.equal(segment(u, status({ branch = "main" })).style, "body.dim" .. base)
    assert.equal(segment(u, status({ branch = "main", untracked = 1 })).style, "ui.statusline.git.dirty" .. base)
    assert.equal(segment(u, status({ branch = "main", staged = 1 })).style, "ui.statusline.git.dirty" .. base)
    assert.equal(segment(u, status({ branch = "main", unstaged = 1, conflicts = 1 })).style, "status.err" .. base)
  end)

  it("is hidden outside a repository and before any status", function()
    local u = ui()
    assert.falsy(segment(u, { repo = false }))
    assert.falsy(segment(u, nil))
    assert.falsy(u:eval("return rb.ui.statusline.segment_render('git', {})"))
    assert.falsy(u:eval("return rb.ui.statusline.segment_render('git', { plugins = { git = { status = 'x' } } })"))
    assert.same(u:diagnostics(), {})
  end)

  it("sits after the working directory in the left group of the default line", function()
    local u = ui()
    local state = with_status(status({ branch = "feature", unstaged = 2 }))
    state.working_dir = "/work/project"
    local line = u:statusline(state)
    local cwd = line:find("project", 1, true)
    local git = line:find("feature ●2", 1, true)
    assert.truthy(cwd, line)
    assert.truthy(git, line)
    assert.truthy(cwd < git, line)
  end)

  it("follows the payloads the daemon half sends", function()
    local u = ui()
    u:plugin_event("git", "status", status({ branch = "first" }))
    assert.matches(u:statusline(), "first")
    u:plugin_event("git", "status", status({ branch = "second", untracked = 1 }))
    assert.matches(u:statusline(), "second %?1")
    u:plugin_event("git", "status", { repo = false })
    assert.falsy(u:statusline():find("second", 1, true))
  end)

  it("is left out with segment = false, and an init.lua UI callback can still place it by id", function()
    local u = ui({ opts = { git = { segment = false } } })
    assert.falsy(u:statusline(with_status(status({ branch = "main" }))):find("main", 1, true))
    assert.equal(segment(u, status({ branch = "main" })).text, "main")
  end)
end)

local DIFF = table.concat({
  " a.txt | 2 +-",
  " 1 file changed, 1 insertion(+), 1 deletion(-)",
  "",
  "diff --git a/a.txt b/a.txt",
  "index 1111111..2222222 100644",
  "--- a/a.txt",
  "+++ b/a.txt",
  "@@ -1 +1 @@",
  "-one",
  "+two",
}, "\n")

local function request_of(u, index)
  local sent = u:sent()
  local entry = sent[index or #sent]
  return entry and entry.PluginRequest
end

describe("/diff", function()
  it("asks the daemon half with the words the user typed", function()
    local u = ui()
    u:command("/diff --staged -- a.txt")
    local asked = request_of(u)
    assert.truthy(asked, "a PluginRequest went out")
    assert.equal(asked.plugin, "git")
    assert.equal(asked.method, "diff")
    assert.same(asked.params, { args = { "--staged", "--", "a.txt" } })
  end)

  it("opens a window with the stat and the patch", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), { text = DIFF, truncated = false, max_bytes = 200000 })
    local screen = joined(u:text())
    assert.matches(screen, "git diff")
    assert.matches(screen, "a%.txt | 2 %+%-")
    assert.matches(screen, "@@ %-1 %+1 @@")
    assert.matches(screen, "%-one")
    assert.matches(screen, "%+two")
    assert.matches(screen, "1%-10 of 10")
  end)

  it("counts no row for the line end git ends its output with", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), { text = DIFF .. "\n", truncated = false, max_bytes = 200000 })
    assert.matches(joined(u:text()), "1%-10 of 10")
  end)

  it("shows the arguments in the title", function()
    local u = ui()
    u:command("/diff --staged")
    u:reply(#u:sent(), { text = DIFF, truncated = false, max_bytes = 200000 })
    assert.matches(joined(u:text()), "git diff %-%-staged")
  end)

  it("says when the diff was cut", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), { text = DIFF, truncated = true, max_bytes = 1024 })
    assert.matches(joined(u:text()), "cut at 1024 bytes")
  end)

  it("scrolls, pages and jumps, and closes with q", function()
    local lines = {}
    for i = 1, 200 do
      lines[i] = "+row " .. i
    end
    local u = ui({ size = { width = 100, height = 24 } })
    u:command("/diff")
    u:reply(#u:sent(), { text = table.concat(lines, "\n"), truncated = false, max_bytes = 200000 })
    -- Rows read "│ +row 7   │": the border, a space, the text.
    local function has(row)
      return joined(u:text()):find("│ +row " .. row .. " ", 1, true) ~= nil
    end
    assert.truthy(has(1))
    assert.falsy(has(100))
    u:press("j")
    assert.falsy(has(1), "one line down")
    assert.truthy(has(2))
    u:press("<Space>")
    assert.falsy(has(2))
    assert.truthy(has(2 + 15), "a page is the rows the view shows less one")
    u:press("G")
    assert.truthy(has(200))
    assert.matches(joined(u:text()), "of 200")
    u:press("k")
    assert.truthy(has(199))
    u:press("gg")
    assert.truthy(has(1))
    u:press("<C-d>")
    assert.falsy(has(1))
    u:press("<PageUp>")
    assert.truthy(has(1))
    u:press("q")
    assert.falsy(joined(u:text()):find("git diff", 1, true), "the window is closed")
  end)

  it("does not scroll past the ends", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), { text = DIFF, truncated = false, max_bytes = 200000 })
    for _ = 1, 5 do
      u:press("k")
    end
    assert.matches(joined(u:text()), "1%-10 of 10")
    for _ = 1, 30 do
      u:press("j")
    end
    assert.matches(joined(u:text()), "%+two")
    assert.same(u:diagnostics(), {})
  end)

  it("tells the user there are no changes, without a window", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), { empty = true, max_bytes = 200000 })
    assert.falsy(joined(u:text()):find("git diff", 1, true))
    assert.matches(joined(u:text()), "No changes%.")
  end)

  it("tells the user what went wrong", function()
    local u = ui()
    u:command("/diff --output=x")
    u:reply(#u:sent(), { error = "/diff does not pass --output=x to git." })
    assert.matches(joined(u:text()), "does not pass %-%-output=x")
  end)

  it("tells the user when the daemon half failed", function()
    local u = ui()
    u:command("/diff")
    u:reply(#u:sent(), nil, "boom")
    assert.matches(joined(u:text()), "/diff: boom")
  end)

  it("runs during a turn", function()
    local u = ui()
    u:command("fix the build")
    local sent = #u:sent()
    u:command("/diff")
    assert.equal(#u:sent(), sent + 1, "the request went out while a turn runs")
    assert.equal(request_of(u).method, "diff")
  end)
end)

describe("the focus", function()
  it("asks the daemon half to read again when the terminal gets it back", function()
    local u = ui()
    u:focus(false)
    for _, entry in ipairs(u:sent()) do
      assert.falsy(entry.PluginRequest and entry.PluginRequest.method == "refresh")
    end
    u:focus(true)
    local asked = request_of(u)
    assert.truthy(asked)
    assert.equal(asked.plugin, "git")
    assert.equal(asked.method, "refresh")
  end)
end)
