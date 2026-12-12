-- The `git` statusline segment (runtime/doc/ui.md, "The git segment"): what
-- the daemon's status snapshot says of the repository, as the default line
-- draws it, and how the segment gives way as the line narrows.

-- The state the line draws from, with `git` as the daemon sends it.
local function state(git)
  return {
    ui = { mode = "insert" },
    working_dir = "/home/me/work/rustbucket",
    model = { current = "glm-5.3" },
    permission = { current_mode = "plan" },
    status = { git = git },
  }
end

local function repo(fields)
  local git = {
    root = "/home/me/work/rustbucket",
    head = { kind = "branch", name = "main" },
    changes = { staged = 0, unstaged = 0, untracked = 0, conflicts = 0, paths = 0 },
  }
  for key, value in pairs(fields or {}) do
    git[key] = value
  end
  return git
end

local function ui(width)
  return rb.test.ui({ size = { width = width or 140, height = 24 } })
end

-- The segment alone, drawn for a line `width` cells wide.
local function segment(u, git, width)
  return u:eval(string.format(
    "return rb.ui.statusline.segment_render('git', rb.json.decode(%q), %d)",
    rb.json.encode(state(git)),
    width or 140
  ))
end

local function text_of(u, git, width)
  local drawn = segment(u, git, width)
  return drawn and drawn.text
end

describe("the git segment", function()
  it("says what each state of the repository is", function()
    local u = ui()
    local dirty = { staged = 1, unstaged = 2, untracked = 1, conflicts = 0, paths = 3 }
    local rows = {
      -- { what, git, the text }
      { "a clean tree", repo(), "main" },
      { "three files changed, one in both the index and the tree",
        repo({ changes = dirty }), "main ●3" },
      { "a file in conflict",
        repo({ changes = { staged = 0, unstaged = 1, untracked = 0, conflicts = 1, paths = 2 } }),
        "main ●1 !1" },
      { "only conflicts",
        repo({ changes = { staged = 0, unstaged = 0, untracked = 0, conflicts = 2, paths = 2 } }),
        "main !2" },
      { "ahead of the upstream",
        repo({ upstream = { name = "origin/main", ahead = 2, behind = 0 } }), "main ↑2" },
      { "behind it",
        repo({ upstream = { name = "origin/main", ahead = 0, behind = 5 } }), "main ↓5" },
      { "ahead and behind, and dirty",
        repo({ changes = dirty, upstream = { name = "origin/main", ahead = 1, behind = 2 } }),
        "main ●3 ↑1 ↓2" },
      { "an upstream that is gone",
        repo({ upstream = { name = "origin/main", ahead = 0, behind = 0, gone = true } }),
        "main" },
      { "a detached head", repo({ head = { kind = "detached", commit = "1bce100" } }),
        "@1bce100" },
      { "a branch with no commit",
        repo({ head = { kind = "unborn", name = "trunk" } }), "trunk" },
      { "a rebase under way",
        repo({ head = { kind = "detached", commit = "1bce100" }, changes = dirty, operation = "rebase" }),
        "@1bce100 ●3 rebase" },
      { "a merge under way", repo({ operation = "merge" }), "main merge" },
      { "a cherry-pick under way", repo({ operation = "cherry_pick" }), "main cherry-pick" },
      { "a read that failed since", repo({ changes = dirty, stale = true }), "main ●3 ?" },
    }
    for _, row in ipairs(rows) do
      assert.equal(row[3], text_of(u, row[2]), row[1])
    end
  end)

  it("shows nothing outside a repository, before the first read, or for a head it cannot name", function()
    local u = ui()
    assert.equal(nil, segment(u, nil))
    assert.equal(nil, segment(u, repo({ head = { kind = "branch", name = "" } })))
    assert.equal(nil, segment(u, repo({ head = { kind = "detached", commit = "" } })))
    assert.equal(nil, segment(u, repo({ head = "main" })))
  end)

  it("styles each part by what it says", function()
    local u = ui()
    local git = repo({
      changes = { staged = 0, unstaged = 1, untracked = 0, conflicts = 1, paths = 2 },
      upstream = { name = "origin/main", ahead = 1, behind = 1 },
      operation = "merge",
      stale = true,
    })
    assert.equal("main ●1 !1 ↑1 ↓1 merge ?", text_of(u, git, 140))
    -- The spans: the style of each, in order, under the segment's own group.
    local spans = u:eval(string.format([[
      return require("rb.ui.statusline_git").spans(rb.json.decode(%q).status.git, 140)
    ]], rb.json.encode(state(git))))
    local got = {}
    for i, span in ipairs(spans) do
      got[i] = span.style
    end
    assert.same({
      "ui.statusline.git.branch",
      "ui.statusline.git.dirty",
      "ui.statusline.git.conflict",
      "ui.statusline.git.ahead",
      "ui.statusline.git.behind",
      "ui.statusline.git.op",
      "ui.statusline.git.stale",
    }, got)
    local clean = u:eval(string.format([[
      return require("rb.ui.statusline_git").spans(rb.json.decode(%q).status.git, 140)
    ]], rb.json.encode(state(repo()))))
    assert.equal("ui.statusline.git.clean", clean[1].style, "a clean tree is the branch name's color")
    assert.equal(1, #clean)
  end)

  it("has a color from the palette in every group, for any theme", function()
    local u = ui()
    for _, name in ipairs({ "branch", "clean", "dirty", "conflict", "ahead", "behind", "op", "stale" }) do
      local style = u:eval(string.format([[return rb.ui.hl.get("ui.statusline.git.%s")]], name))
      assert.truthy(style and style.fg, name .. " has a foreground")
    end
  end)
end)

describe("the git segment in the default line", function()
  it("sits after the folder, before what the usage component adds", function()
    local u = ui(140)
    local line = u:statusline(state(repo({
      changes = { staged = 0, unstaged = 3, untracked = 0, conflicts = 0, paths = 3 },
    })))
    local at = line:find("rustbucket │ main ●3", 1, true)
    assert.truthy(at, line)
  end)

  it("follows the status the daemon sends", function()
    local u = ui(140)
    local function send(git)
      u:receive({ StatusChanged = { status = {
        provider = "p", model = "m", mode = "regular", cwd = "/work/rustbucket",
        context = { used = 0 }, queued_inputs = 0, running_jobs = 0, running_agents = 0,
        git = git,
      } } })
    end
    send(repo({ head = { kind = "branch", name = "feat/kit" },
      changes = { staged = 0, unstaged = 2, untracked = 0, conflicts = 0, paths = 2 } }))
    assert.matches(u:statusline(), "feat/kit ●2", "the line draws what the event says")
    send(nil)
    assert.falsy(u:statusline():find("feat/kit", 1, true), "a directory that left the repository shows none")
  end)

  it("is left out with `hide`, and a hook can edit it", function()
    local u = rb.test.ui({
      size = { width = 140, height = 24 },
      files = { ["init.lua"] = [[
        rb.ui.hook.set("statusline.segment", function(vm, ctx)
          local node = ctx.default()
          if node then node.text = "branch:" .. node.text end
          return node
        end, { key = "git" })
      ]] },
    })
    assert.matches(u:statusline(state(repo())), "branch:main")
    local hidden = rb.test.ui({
      size = { width = 140, height = 24 },
      files = { ["init.lua"] = "rb.opt.ui.statusline = { segments = { git = { hide = true } } }" },
    })
    assert.falsy(hidden:statusline(state(repo())):find("main", 1, true))
  end)
end)

-- The forms of the segment as the texts they draw, the whole one first.
local function forms_of(u, git)
  return u:eval(string.format([[
    local out = {}
    for i, spans in ipairs(require("rb.ui.statusline_git").forms(rb.json.decode(%q).status.git)) do
      local text = {}
      for j, span in ipairs(spans) do text[j] = span.text end
      out[i] = table.concat(text)
    end
    return out
  ]], rb.json.encode(state(git))))
end

describe("the git segment on a narrow line", function()
  local LONG = "feature/PROJ-1234-add-the-new-widget-to-the-dashboard"
  local dirty = { staged = 1, unstaged = 2, untracked = 1, conflicts = 0, paths = 3 }

  it("offers smaller forms, down to the marks that matter", function()
    local u = ui()
    local rebase = repo({
      head = { kind = "branch", name = LONG },
      changes = { staged = 0, unstaged = 1, untracked = 0, conflicts = 2, paths = 3 },
      upstream = { name = "origin/x", ahead = 3, behind = 1 },
      operation = "cherry_pick",
    })
    assert.same({
      "feature/…et-to-the-dashboard ●1 !2 ↑3 ↓1 cherry-pick",
      "feature/…dashboard ●1 !2 ↑3 ↓1 pick",
      "feature/PRO… ● ! ↑↓ pick",
      "feature… pick !",
      "pick !",
      "!",
    }, forms_of(u, rebase))
  end)

  it("leaves out a form that says what the one before it said", function()
    local u = ui()
    assert.same({ "main" }, forms_of(u, repo()))
    assert.same({ "main ●3", "main ●" , "●" }, forms_of(u, repo({ changes = dirty })))
    -- An operation with no conflict ends in `!` as well.
    assert.same({ "main merge", "merge", "!" }, forms_of(u, repo({ operation = "merge" })))
    assert.same({ "@1bce100 ●3", "@1bce100 ●", "●" },
      forms_of(u, repo({ head = { kind = "detached", commit = "1bce100" }, changes = dirty })))
  end)

  it("cuts a long name by what the form allows, and keeps the end of a path-like one", function()
    local u = ui()
    local forms = forms_of(u, repo({ head = { kind = "branch", name = LONG }, changes = dirty }))
    assert.equal("feature/…et-to-the-dashboard ●3", forms[1])
    assert.equal("feature/…dashboard ●3", forms[2])
    assert.equal("feature/PRO… ●", forms[3])
    -- A name with no slash loses its tail.
    local plain = forms_of(u, repo({ head = { kind = "branch", name = "a-very-long-branch-name-indeed-yes" } }))
    assert.same({ "a-very-long-branch-name-ind…", "a-very-long-branc…", "a-very-long…" }, {
      plain[1], plain[2], plain[3],
    })
  end)

  -- The status line the screen shows at a width: the model and the folder,
  -- then the branch, then the hint and the mode.
  local function line(width, git)
    local u = ui(width)
    u:receive({ SessionOpened = {
      session_id = "s1", messages = {}, earlier = 0, permission_mode = "regular",
      usage_total = { input_tokens = 0, output_tokens = 0 }, last_context_tokens = 0,
      working_dir = "/home/me/work/rustbucket", config_paths = {},
      provider = "anthropic", model = "claude-sonnet-5-5",
    } })
    u:receive({ StatusChanged = { status = {
      provider = "anthropic", model = "claude-sonnet-5-5", mode = "regular",
      cwd = "/home/me/work/rustbucket", context = { used = 0 },
      queued_inputs = 0, running_jobs = 0, running_agents = 0, git = git,
    } } })
    local rows = u:text()
    for i = #rows, 1, -1 do
      if rows[i]:find("%S") then
        return rows[i]
      end
    end
    return ""
  end

  local function has(drawn, text)
    return drawn:find(text, 1, true) ~= nil
  end

  it("takes the smaller forms in turn as the line narrows, and drops the segment last", function()
    local git = repo({
      head = { kind = "branch", name = LONG },
      changes = { staged = 0, unstaged = 4, untracked = 0, conflicts = 0, paths = 4 },
      upstream = { name = "origin/x", ahead = 2, behind = 1 },
    })
    assert.truthy(has(line(140, git), "feature/…et-to-the-dashboard ●4 ↑2 ↓1"))
    -- The folder goes, and the branch keeps its whole form.
    assert.truthy(has(line(80, git), "claude-sonnet-5-5 │ feature/…et-to-the-dashboard ●4 ↑2 ↓1"), line(80, git))
    assert.truthy(has(line(60, git), "claude-sonnet-5-5 │ feature/PRO… ● ↑↓"), line(60, git))
  end)

  it("keeps an operation and a conflict at 60 cells, where the counts are long gone", function()
    local git = repo({
      head = { kind = "detached", commit = "1bce100" },
      changes = { staged = 0, unstaged = 1, untracked = 0, conflicts = 2, paths = 3 },
      operation = "rebase",
    })
    assert.truthy(has(line(120, git), "@1bce100 ●1 !2 rebase"))
    assert.truthy(has(line(60, git), "claude-sonnet-5-5 │ @1bce100 ●1 !2 rebase"), line(60, git))
    -- Where even the folder and the counts are out of the question, the
    -- operation and the conflict stay.
    assert.truthy(has(line(46, git), "claude-sonnet-5-5 │ rebase !"), line(46, git))
    -- And beside the model, when nothing else fits, a single mark.
    assert.truthy(has(line(40, git), "claude-sonnet-5-5 │ !"), line(40, git))
  end)

  it("outlasts the folder, which goes before the branch does", function()
    local git = repo({ changes = dirty })
    -- The left group holds the model, the folder and the branch. The hint
    -- goes first and the branch stays.
    local wide = line(120, git)
    assert.truthy(has(wide, "claude-sonnet-5-5 │ rustbucket │ main ●3"), wide)
    assert.truthy(has(wide, "shortcuts"))
    local mid = line(60, git)
    assert.falsy(has(mid, "shortcuts"), mid)
    assert.truthy(has(mid, "rustbucket │ main ●3"), mid)
    -- Then the folder goes, and the branch is left with the model.
    local narrow = line(50, git)
    assert.falsy(has(narrow, "rustbucket"), narrow)
    assert.truthy(has(narrow, "claude-sonnet-5-5 │ main ●3"), narrow)
    -- Past the smallest form the branch goes too, and the model stays.
    local tight = line(30, git)
    assert.falsy(has(tight, "main"), tight)
    assert.truthy(has(tight, "claude-sonnet-5-5"), tight)
  end)

  it("draws the same forms at 100 cells as the panel's room allows, not a smaller one", function()
    local git = repo({
      head = { kind = "branch", name = LONG },
      changes = dirty,
    })
    -- 100 cells is room for the 18-cell name, and more, beside a model and a
    -- folder; at 60 the folder goes to make room for the branch.
    local at100 = line(100, git)
    assert.truthy(has(at100, "rustbucket │ feature/…"), at100)
    assert.falsy(has(at100, "featur…"), at100)
    local at60 = line(60, git)
    assert.falsy(has(at60, "featur… "), at60)
    assert.truthy(has(at60, "feature/…"), at60)
  end)
end)

describe("the git state in /status", function()
  it("shows the branch with the same marks", function()
    local u = ui(120)
    u:receive({ StatusChanged = { status = {
      provider = "p", model = "m", mode = "regular", cwd = "/work/rustbucket",
      context = { used = 0 }, queued_inputs = 0, running_jobs = 0, running_agents = 0,
      git = repo({
        head = { kind = "branch", name = "feat/kit" },
        changes = { staged = 0, unstaged = 3, untracked = 0, conflicts = 0, paths = 3 },
        upstream = { name = "origin/feat/kit", ahead = 2, behind = 0 },
      }),
    } } })
    u:command("/status")
    local screen = table.concat(u:text(), "\n")
    assert.truthy(screen:find("feat/kit ●3 ↑2", 1, true), screen)
  end)
end)

describe("the terminal's focus", function()
  it("asks the daemon to read the repository again when the window gets it back", function()
    local u = ui()
    u:receive({ SessionOpened = {
      session_id = "s1", messages = {}, earlier = 0, permission_mode = "regular",
      usage_total = { input_tokens = 0, output_tokens = 0 }, last_context_tokens = 0,
      working_dir = "/work/rustbucket", config_paths = {},
    } })
    u:focus(false)
    local function asked()
      local n = 0
      for _, request in ipairs(u:sent()) do
        if request.RefreshGitStatus then
          n = n + 1
        end
      end
      return n
    end
    assert.equal(0, asked(), "losing focus asks nothing")
    u:focus(true)
    assert.equal(1, asked())
    u:focus(true)
    assert.equal(1, asked(), "a focus that did not change asks nothing")
  end)
end)
