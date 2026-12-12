-- The UI half: the diff window.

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
