local DUMP = [[
rb.commands.register("dump", {
  description = "render the transcript",
  run = function(ctx)
    ctx.reply(rb.export.markdown.render(rb.session.transcript()))
  end,
})
]]

local function say(text)
  return { { text = text or "ok" } }
end

describe("rb.session.transcript and rb.export.markdown", function()
  it("hands a plugin the saved session", function()
    -- With the `rustbucket` component off: its skills note would be the
    -- transcript's second message.
    local s = rb.test.session({
      init = [[
        rb.opt.rustbucket = { enabled = false }
        rb.commands.register("peek", {
          description = "show the transcript header",
          run = function(ctx)
            local t = rb.session.transcript()
            ctx.reply(t.id .. "|" .. t.title .. "|" .. #t.messages .. "|" .. t.messages[1].role)
          end,
        })
      ]],
    })
    s:turn("Explain the build", { say("It builds.") })
    local out = s:command("peek").replies[1]
    local id, title, count, role = out:match("^(.-)|(.-)|(%d+)|(%a+)$")
    assert.equal(id, s.id)
    assert.equal(title, "Explain the build")
    assert.equal(tonumber(count), 2)
    assert.equal(role, "User")
  end)

  it("renders the Markdown the export writes", function()
    local s = rb.test.session({ init = DUMP })
    s:turn("Explain the build", { say("It builds.") })
    local md = s:command("dump").replies[1]
    assert.truthy(md:find("^<!%-%- rustbucket export %-%->\n\n# Explain the build\n"))
    assert.truthy(md:find("## User\n\nExplain the build\n", 1, true))
    assert.truthy(md:find("## Assistant\n\nIt builds.\n", 1, true))
  end)

  it("lets the user replace one function of the format", function()
    local s = rb.test.session({
      init = DUMP .. [[
        local md = require("rb.export.markdown")
        md.header = function(session) return "TITLE " .. session.title .. "\n" end
      ]],
    })
    s:turn("Explain the build", { say("It builds.") })
    local out = s:command("dump").replies[1]
    assert.truthy(out:find("^TITLE Explain the build\n## User"))
  end)

  it("formats time, sizes and fences the way the file shows them", function()
    local s = rb.test.session()
    local r = s:eval([[
      local md = require("rb.export.markdown")
      return {
        md.format_time(0),
        md.format_time(1709164800),
        md.human_bytes(1536),
        md.human_bytes(900),
        md.human_bytes(3 * 1024 * 1024),
        md.fenced("", "a ``` b"),
        md.capped(string.rep("x", 4050)):sub(-33),
        md.trim_end("keep\n \t\u{3000}"),
      }
    ]])
    assert.equal(r[1], "1970-01-01 00:00 UTC")
    assert.equal(r[2], "2024-02-29 00:00 UTC")
    assert.equal(r[3], "2 KB")
    assert.equal(r[4], "900 B")
    assert.equal(r[5], "3.0 MB")
    assert.equal(r[6], "````\na ``` b\n````\n\n")
    assert.equal(r[7], "\n[... 50 more characters omitted]")
    assert.equal(r[8], "keep")
  end)
end)
