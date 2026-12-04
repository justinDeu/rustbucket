local function eval(code)
  return rb.test.session():eval(code)
end

describe("util loading", function()
  it("reaches modules as fields and through require", function()
    local s = rb.test.session()
    assert.truthy(s:eval("return rb.util.str.trim == require('rb.util.str').trim"))
    assert.truthy(s:eval("return rb.util.tbl == require('rb.util.tbl')"))
  end)

  it("gives nil for a module that does not exist", function()
    assert.equal(nil, eval("return rb.util.nope"))
  end)
end)

describe("util.str", function()
  local function call(expr)
    return rb.test.session():eval("local str = rb.util.str; return " .. expr)
  end

  it("trims both ends", function()
    assert.equal("a b", call([[str.trim("  \t a b \n")]]))
    assert.equal("", call([[str.trim("   ")]]))
    assert.equal("", call([[str.trim("")]]))
    assert.equal("x", call([[str.trim("x")]]))
  end)

  it("errors on a non-string trim", function()
    assert.errors(function()
      call("str.trim(nil)")
    end)
  end)

  it("tells blank text", function()
    assert.equal(true, call([[str.is_blank("")]]))
    assert.equal(true, call([[str.is_blank(" \n\t")]]))
    assert.equal(true, call("str.is_blank(nil)"))
    assert.equal(false, call([[str.is_blank(" a ")]]))
  end)

  it("splits lines and keeps the empty ones", function()
    assert.same({ "" }, call([[str.split_lines("")]]))
    assert.same({ "a", "b" }, call([[str.split_lines("a\nb")]]))
    assert.same({ "a", "", "b" }, call([[str.split_lines("a\n\nb")]]))
    assert.same({ "a", "" }, call([[str.split_lines("a\n")]]))
  end)

  it("truncates by codepoint", function()
    assert.equal("abc", call([[str.truncate_chars("abc", 3)]]))
    assert.equal("ab…", call([[str.truncate_chars("abcd", 2)]]))
    assert.equal("éé…", call([[str.truncate_chars("éééé", 2)]]))
    assert.equal("a...", call([[str.truncate_chars("abc", 1, "...")]]))
    assert.equal("12", call("str.truncate_chars(12, 5)"))
    assert.equal("…", call([[str.truncate_chars("abc", 0)]]))
  end)

  it("returns text that is not UTF-8 whole", function()
    assert.equal(4, call([[#str.truncate_chars("a\255bc", 2)]]))
  end)
end)

describe("util.tbl", function()
  local function call(expr)
    return rb.test.session():eval("local tbl = rb.util.tbl; return " .. expr)
  end

  it("extends in place and returns the target", function()
    assert.same({ a = 1, b = 3, c = 4 }, call("tbl.extend({ a = 1, b = 2 }, { b = 3, c = 4 })"))
    assert.truthy(rb.test.session():eval("local t = {}; return rb.util.tbl.extend(t, { x = 1 }) == t and t.x == 1"))
  end)

  it("extends from nothing", function()
    assert.same({ a = 1 }, call("tbl.extend({ a = 1 }, nil)"))
    assert.same({}, call("tbl.extend({}, {})"))
  end)

  it("inspects scalars", function()
    assert.equal('"a\\"b"', call([[tbl.inspect('a"b')]]))
    assert.equal("null", call("tbl.inspect(nil)"))
    assert.equal("3", call("tbl.inspect(3)"))
    assert.equal("true", call("tbl.inspect(true)"))
  end)

  it("inspects lists and maps", function()
    assert.equal("[]", call("tbl.inspect({})"))
    assert.equal('[1, "a", [2]]', call([[tbl.inspect({ 1, "a", { 2 } })]]))
    assert.equal("[1, null, 3]", call("tbl.inspect({ 1, nil, 3 })"))
    assert.equal("{ a: 1, b: [true] }", call("tbl.inspect({ b = { true }, a = 1 })"))
  end)
end)

describe("util.str.first_line and util.tbl.deep_copy", function()
  it("takes the first line", function()
    assert.equal("a", eval([[return rb.util.str.first_line("a\nb")]]))
    assert.equal("", eval([[return rb.util.str.first_line("\nb")]]))
    assert.equal("5", eval([[return rb.util.str.first_line(5)]]))
  end)

  it("copies nested tables, keeps sharing and survives a cycle", function()
    local r = eval([[
      local tbl = rb.util.tbl
      local inner = { 1, 2 }
      local source = { a = inner, b = inner, n = { m = "x" } }
      source.me = source
      local copy = tbl.deep_copy(source)
      return {
        distinct = copy ~= source and copy.a ~= source.a,
        shared = copy.a == copy.b,
        cycle = copy.me == copy,
        value = copy.n.m,
        list = copy.a[2],
        scalar = tbl.deep_copy(7),
      }
    ]])
    assert.same({ distinct = true, shared = true, cycle = true, value = "x", list = 2, scalar = 7 }, r)
  end)
end)
