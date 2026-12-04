-- Push-to-talk dictation: the key and the statusline segment. The recorder
-- and the speech engine are Rust, so no spec starts them.

local function bar(u, dictation)
  return u:statusline({ dictation = dictation })
end

describe("the statusline segment", function()
  it("is hidden while dictation is off", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    local line = bar(u, { enabled = false, phase = "idle" })
    assert.falsy(line:find("🎙", 1, true))
    assert.falsy(line:find("REC", 1, true))
  end)

  it("shows a quiet mark when armed and idle", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    assert.matches(bar(u, { enabled = true, phase = "idle" }), "🎙")
  end)

  it("is loud while recording", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    assert.matches(bar(u, { enabled = true, phase = "recording", spinner = "*" }), "REC")
  end)

  it("names the phase while it transcribes and refines", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    assert.matches(bar(u, { enabled = true, phase = "transcribing", spinner = "-" }), "transcribing")
    assert.matches(bar(u, { enabled = true, phase = "refining", spinner = "-" }), "refining")
  end)

  it("says what went wrong", function()
    local u = rb.test.ui({ size = { width = 160, height = 24 } })
    assert.matches(
      bar(u, { enabled = true, phase = "error", error = "no microphone" }),
      "no microphone"
    )
  end)
end)

describe("the key", function()
  it("binds Ctrl-Shift-D to toggle dictation in insert mode", function()
    local u = rb.test.ui()
    local keys = u:eval('return rb.ui.keymap.lookup("insert", "dictation.toggle")')
    assert.same(keys, { "ctrl-shift-d" })
  end)

  -- The key is a `keys` entry of the manifest, so a spec of the user's
  -- replaces it and `keys = false` drops it.
  it("is replaced by the keys of a spec", function()
    local u = rb.test.ui({
      files = {
        ["init.lua"] = [[
          rb.plugins.setup({ spec = { { "dictation", keys = {
            { "<C-t>", "dictation.toggle", desc = "mine" },
          } } } })
        ]],
      },
    })
    assert.same(u:eval('return rb.ui.keymap.lookup("insert", "dictation.toggle")'), { "ctrl-t" })
  end)

  it("is dropped by keys = false", function()
    local u = rb.test.ui({
      files = { ["init.lua"] = 'rb.plugins.setup({ spec = { { "dictation", keys = false } } })' },
    })
    assert.same(u:eval('return rb.ui.keymap.lookup("insert", "dictation.toggle")'), {})
  end)

  it("can be rebound from init.lua", function()
    local u = rb.test.ui({
      files = {
        ["init.lua"] = [[
          rb.ui.keymap.unset("insert", "<C-S-d>")
          rb.ui.keymap.set("insert", "<C-t>", "dictation.toggle")
        ]],
      },
    })
    assert.same(u:eval('return rb.ui.keymap.lookup("insert", "dictation.toggle")'), { "ctrl-t" })
  end)
end)

describe("the options", function()
  local function enabled(u)
    return u:eval("return rb.dictation.enabled()")
  end

  it("go to rb.dictation.setup when any is set", function()
    -- Dictation starts enabled, so only a setup that ran can turn it off.
    local on = rb.test.ui()
    assert.equal(enabled(on), true)
    local off = rb.test.ui({
      opts = { dictation = { enabled = false, mode = "toggle", tap_threshold_ms = 300 } },
    })
    assert.same(off:diagnostics(), {})
    assert.equal(enabled(off), false)
  end)

  it("apply explicit init.lua dictation options after plugin setup", function()
    local u = rb.test.ui({
      files = { ["init.lua"] = "rb.opt.ui.dictation = { enabled = false }" },
    })
    assert.equal(enabled(u), false)
  end)

  it("fail loudly when the engine they name does not exist", function()
    local u = rb.test.ui()
    assert.errors(function()
      u:eval('rb.dictation.setup({ stt = { engine = "bogus" } })')
    end, "engine")
  end)
end)

describe("/dictation", function()
  -- The spec UI is isolated: it has no microphone, so the command says so and
  -- changes nothing.
  it("is unavailable in an isolated UI", function()
    local u = rb.test.ui()
    u:command("/dictation on")
    assert.matches(rb.json.encode(u:notifications()), "unavailable in an isolated UI")
  end)

  it("runs its subcommands over the host API", function()
    local u = rb.test.ui()
    u:eval("rb.dictation.available = function() return true end")
    u:command("/dictation refine maybe")
    assert.matches(rb.json.encode(u:notifications()), "usage: /dictation refine on|off")
    u:command("/dict bogus")
    assert.matches(rb.json.encode(u:notifications()), "unknown /dictation subcommand")
    u:command("/dictation setup")
    assert.matches(rb.json.encode(u:notifications()), "whisper.cpp")
  end)
end)
