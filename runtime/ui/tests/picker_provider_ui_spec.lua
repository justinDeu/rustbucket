-- The provider picker built-in (`runtime/ui/lua/rb/ui/pickers/provider.lua`):
-- the rows and auth words, the verification pass, Enter on each kind of
-- entry, the masked key prompt, the ChatGPT sign-in with its URL view, and
-- the contracts around it: the columns option, the auth groups, the
-- `picker.row` hook and `rb.ui.replace`.

local function ui(init)
  return rb.test.ui({ size = { width = 100, height = 40 }, files = { ["init.lua"] = init or "" } })
end

local function joined(u)
  return table.concat(u:text(), "\n")
end

-- A key fixture. Never a real key.
local SECRET = "sk-fixture-0000-not-a-key"

local PROVIDERS = {
  { name = "zai", description = "Z.ai", kind = "zai",
    auth = { kind = "env_key", var = "ZAI_API_KEY", present = true, check = "verified" } },
  { name = "acme", description = "Acme", kind = "acme", register_env_var = "ACME_KEY",
    auth = { kind = "not_registered", register_hint = "ACME_KEY" } },
  { name = "plain", description = "No env", kind = "plain",
    auth = { kind = "not_registered", register_hint = "a key" } },
  { name = "chatgpt", description = "ChatGPT", kind = "openai-codex",
    auth = { kind = "not_registered", register_hint = "sign in" } },
  { name = "codex", description = "Codex", kind = "openai-codex",
    auth = { kind = "oauth", logged_in = false } },
}

local function open(u, providers, current)
  u:eval([[rb.ui.pickers.open("provider")]])
  providers = providers or PROVIDERS
  for _, info in ipairs(providers) do
    info.description = info.description or ""
    info.kind = info.kind or info.name
  end
  u:receive({ ProviderList = { providers = providers or PROVIDERS, current = current or "zai" } })
end

local function requests(u, name)
  local found = {}
  for _, request in ipairs(u:sent()) do
    if type(request) == "table" and request[name] ~= nil then
      found[#found + 1] = request[name]
    elseif request == name then
      found[#found + 1] = true
    end
  end
  return found
end

-- Whether a value holds the string anywhere inside it.
local function holds(value, needle)
  if type(value) == "string" then
    return value:find(needle, 1, true) ~= nil
  elseif type(value) == "table" then
    for k, v in pairs(value) do
      if holds(k, needle) or holds(v, needle) then
        return true
      end
    end
  end
  return false
end

-- Move the highlight to the row of `name` by typing it into the query.
local function pick(u, name)
  for ch in name:gmatch(".") do
    u:press(ch)
  end
end

describe("the provider picker", function()
  it("lists providers with their auth words and asks the daemon", function()
    local u = ui()
    open(u)
    local text = joined(u)
    assert.truthy(text:find("Providers", 1, true), "the title shows:\n" .. text)
    assert.truthy(text:find("\u{25cf} zai", 1, true), "the current provider is marked")
    assert.truthy(text:find("key verified", 1, true))
    assert.truthy(text:find("not registered", 1, true))
    assert.truthy(text:find("not signed in", 1, true))
    assert.equal(1, #requests(u, "ListProviders"))
    assert.equal(1, #requests(u, "VerifyProviders"))
    assert.falsy(text:find("models", 1, true), "no model counts are held: the column is left out")
  end)

  it("words each status", function()
    local u = ui()
    open(u, {
      { name = "a", auth = { kind = "env_key", var = "A_KEY", present = false } },
      { name = "b", auth = { kind = "env_key", var = "B_KEY", present = true, check = "rejected" } },
      { name = "c", auth = { kind = "env_key", var = "C_KEY", present = true, check = "not_applicable" } },
      { name = "d", auth = { kind = "stored_key", present = false } },
      { name = "e", auth = { kind = "stored_key", present = true, check = "verified" } },
      { name = "f", auth = { kind = "stored_key", present = true, check = "rejected" } },
      { name = "g", auth = { kind = "oauth", logged_in = true } },
      { name = "h", auth = { kind = "oauth", logged_in = true, stale = true } },
      { name = "i", auth = { kind = "no_auth" } },
    }, "a")
    local text = joined(u)
    for _, word in ipairs({
      "missing $A_KEY", "key rejected by endpoint", "env C_KEY set", "no stored key",
      "stored key verified", "stored key rejected by endpoint",
      "signed in", "sign-in stale", "no auth",
    }) do
      assert.truthy(text:find(word, 1, true), word .. " shows:\n" .. text)
    end
  end)

  it("shows verifying until the pass is done", function()
    local u = ui()
    open(u, {
      { name = "k", auth = { kind = "env_key", var = "K", present = true, check = "unverified" } },
      { name = "s", auth = { kind = "stored_key", present = true, check = "unverified" } },
    }, "k")
    assert.truthy(joined(u):find("verifying", 1, true), "verifying shows:\n" .. joined(u))
    u:receive("ProviderVerificationDone")
    local text = joined(u)
    assert.falsy(text:find("verifying", 1, true), "verifying is gone:\n" .. text)
    assert.truthy(text:find("key set, unverified", 1, true))
    assert.truthy(text:find("stored key present", 1, true))
  end)

  it("keeps the highlight on a refresh and the query typed", function()
    local u = ui()
    open(u)
    pick(u, "acm")
    u:receive({ ProviderList = { providers = PROVIDERS, current = "zai" } })
    u:press("<CR>")
    assert.truthy(joined(u):find("API key for acme", 1, true), "Enter still chose acme")
  end)

  it("Enter on a registered entry only says so", function()
    local u = ui()
    open(u)
    u:press("<CR>")
    assert.truthy(joined(u):find("zai is registered and active. Use /model to switch.", 1, true), joined(u))
    assert.equal(0, #requests(u, "SetModel"))
    assert.equal(0, #requests(u, "RegisterProvider"))
    assert.equal(0, #requests(u, "ProviderLogin"))
  end)

  it("Enter on an oauth entry signs in", function()
    local u = ui()
    open(u)
    pick(u, "codex")
    u:press("<CR>")
    local logins = requests(u, "ProviderLogin")
    assert.equal(1, #logins)
    assert.equal(0, #requests(u, "RegisterProvider"))
  end)

  it("Enter on the unregistered codex entry registers oauth then signs in", function()
    local u = ui()
    open(u)
    pick(u, "chatgpt")
    u:press("<CR>")
    local registered = requests(u, "RegisterProvider")
    assert.equal(1, #registered, joined(u))
    assert.equal("chatgpt", registered[1].provider)
    assert.equal("o_auth", registered[1].auth.method)
    assert.equal("s-1", registered[1].session_id)
    local logins = requests(u, "ProviderLogin")
    assert.equal(1, #logins)
    assert.equal("s-1", logins[1].session_id)
  end)

  it("registers an env provider with a pasted key, masked and sent once", function()
    local u = ui()
    open(u)
    pick(u, "acme")
    u:press("<CR>")
    assert.truthy(joined(u):find("API key for acme", 1, true), "the prompt shows")
    u:paste(SECRET)
    local text = joined(u)
    assert.falsy(text:find(SECRET, 1, true), "the key is masked on screen:\n" .. text)
    u:press("<CR>")
    local registered = requests(u, "RegisterProvider")
    assert.equal(1, #registered)
    assert.equal("stored", registered[1].auth.method)
    assert.equal(SECRET, registered[1].auth.key)
    assert.falsy(joined(u):find(SECRET, 1, true), "the key is not drawn after the submit")
    for _, request in ipairs(u:sent()) do
      if type(request) ~= "table" or request.RegisterProvider == nil then
        assert.falsy(holds(request, SECRET), "the key is in a request other than RegisterProvider")
      end
    end
  end)

  it("a blank key registers with the env var", function()
    local u = ui()
    open(u)
    pick(u, "acme")
    u:press("<CR>")
    u:press("<CR>")
    local registered = requests(u, "RegisterProvider")
    assert.equal(1, #registered)
    assert.equal("env", registered[1].auth.method)
  end)

  it("a blank key without an env var is an error", function()
    local u = ui()
    open(u)
    pick(u, "plain")
    u:press("<CR>")
    u:press("<CR>")
    assert.equal(0, #requests(u, "RegisterProvider"))
    assert.truthy(joined(u):find("A key is required to register this provider", 1, true))
  end)

  it("Esc cancels the key prompt and keeps the list", function()
    local u = ui()
    open(u)
    pick(u, "acme")
    u:press("<CR>")
    u:press("<Esc>")
    local text = joined(u)
    assert.truthy(text:find("Registration cancelled", 1, true), text)
    assert.truthy(text:find("Providers", 1, true), "the list is back")
    assert.equal(0, #requests(u, "RegisterProvider"))
    u:press("<Esc>")
    assert.falsy(joined(u):find("Providers", 1, true), "a second Esc closes")
  end)

  it("reopens the list with an empty query after a flow", function()
    local u = ui()
    open(u)
    pick(u, "acme")
    u:press("<CR>")
    u:press("<Esc>")
    local text = joined(u)
    assert.truthy(text:find("Registration cancelled", 1, true), text)
    assert.falsy(text:find("acme  ", 1, true) and not text:find("zai", 1, true), "the list is unfiltered")
    assert.truthy(text:find("zai", 1, true), "every row is back:\n" .. text)
    assert.truthy(text:find("chatgpt", 1, true))
  end)

  it("paste in the list is ignored", function()
    local u = ui()
    open(u)
    u:paste(SECRET)
    local text = joined(u)
    assert.falsy(text:find(SECRET, 1, true), "the list took no paste:\n" .. text)
  end)
end)

describe("the provider picker's sign-in", function()
  local function signing_in(init)
    local u = ui(init)
    open(u)
    pick(u, "codex")
    u:press("<CR>")
    return u
  end

  it("shows the URL wrapped and scrollable", function()
    local u = signing_in()
    local url = "https://auth.example.com/authorize?" .. string.rep("q=abcdefghij&", 40) .. "end"
    u:receive({ ProviderLoginUrl = { url = url } })
    local text = joined(u)
    assert.truthy(text:find("https://auth.example.com/authorize", 1, true), text)
    assert.falsy(text:find(url, 1, true), "a long URL does not fit one row")
    u:press("<Down>")
    u:press("<Down>")
    u:press("<Up>")
    -- Enter does nothing while the login owns the window.
    local before = #requests(u, "ProviderLogin")
    u:press("<CR>")
    assert.equal(before, #requests(u, "ProviderLogin"))
  end)

  it("a failed login keeps the window with the message", function()
    local u = signing_in()
    u:receive({ ProviderLoginResult = { provider = "codex", ok = false, message = "denied by user" } })
    local text = joined(u)
    assert.truthy(text:find("denied by user", 1, true), text)
    assert.truthy(text:find("Providers", 1, true), "the window stays")
  end)

  it("a successful login closes the window and notifies", function()
    local u = signing_in()
    u:receive({ ProviderLoginResult = { provider = "codex", ok = true } })
    local text = joined(u)
    assert.falsy(text:find("Providers", 1, true), "the window closed:\n" .. text)
    assert.truthy(text:find("provider: codex (signed in)", 1, true), text)
  end)

  it("a result after Esc is one notice", function()
    local u = signing_in()
    u:press("<Esc>")
    u:receive({ ProviderLoginResult = { provider = "codex", ok = true } })
    assert.truthy(joined(u):find("provider: codex (signed in)", 1, true))
  end)

  it("o and c act on the URL, with no modifier, and rebind", function()
    local u = signing_in([[
      rb.ui.keymap.set("window", "<C-y>", "provider_url.copy", { context = "win:providers" })
    ]])
    local url = "https://auth.example.com/x"
    u:receive({ ProviderLoginUrl = { url = url } })
    u:press("<C-o>")
    u:press("<A-c>")
    assert.same({}, u:opened(), "a modified key did not open")
    assert.same({}, u:clipboard(), "a modified key did not copy")
    u:press("<C-y>")
    assert.same({ url }, u:clipboard(), "the user's binding copies the full URL")
    u:press("o")
    assert.same({ url }, u:opened(), "o hands the URL to the opener")
    u:press("c")
    assert.same({ url, url }, u:clipboard())
  end)

  it("o refuses a non-http URL", function()
    local u = signing_in()
    u:receive({ ProviderLoginUrl = { url = "file:///etc/passwd" } })
    u:press("o")
    assert.same({}, u:opened(), "nothing was launched")
  end)
end)

describe("the provider picker's contracts", function()
  it("takes its columns from the option", function()
    local u = ui([[rb.opt.ui.picker = { columns = { provider = { "auth", "name" } } }]])
    open(u)
    for _, row in ipairs(u:text()) do
      if row:find("key verified", 1, true) then
        assert.truthy(row:find("key verified", 1, true) < row:find("zai", 1, true), row)
        return
      end
    end
    error("the zai row never drew")
  end)

  it("draws auth words from ui.picker.auth.* groups", function()
    local u = ui([[rb.ui.hl.set("ui.picker.auth.ok", { fg = "#123456" })]])
    open(u)
    local f = u:frame()
    local found = false
    for y = 0, f.height - 1 do
      local row = {}
      for x = 0, f.width - 1 do
        row[#row + 1] = f.cells[y * f.width + x + 1].symbol
      end
      local line = table.concat(row)
      local at = line:find("key verified", 1, true)
      if at then
        found = f.cells[y * f.width + at].fg == "Rgb(18, 52, 86)"
      end
    end
    assert.truthy(found, "the ok group colors the verified word")
  end)

  it("rewords a status by option", function()
    local u = ui([[rb.opt.ui.picker = { text = { auth = { key_verified = "GOOD KEY" } } }]])
    open(u)
    assert.truthy(joined(u):find("GOOD KEY", 1, true))
  end)

  it("a picker.row hook keyed to provider rewrites a cell", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function(vm, ctx)
        if vm.value.name == "zai" then
          return { { text = "HOOKED" }, ctx.default()[2] }
        end
      end, { key = "provider" })
    ]])
    open(u)
    local text = joined(u)
    assert.truthy(text:find("HOOKED", 1, true), text)
    assert.truthy(text:find("key verified", 1, true), "ctx.default stands in")
  end)

  it("keeps the built-in when the hook raises", function()
    local u = ui([[
      rb.ui.hook.set("picker.row", function() error("no rows today") end, { key = "provider" })
    ]])
    open(u)
    assert.truthy(joined(u):find("\u{25cf} zai", 1, true))
  end)

  it("runs a replacement and restore brings the built-in back", function()
    local u = ui([[
      rb.ui.replace("picker.provider", function()
        rb.ui.picker.open({ id = "instead", title = "REPLACED",
          items = { { label = "one" } }, on_select = function() end })
        return true
      end)
    ]])
    u:eval([[rb.ui.pickers.open("provider")]])
    assert.truthy(joined(u):find("REPLACED", 1, true))
    assert.equal(0, #requests(u, "ListProviders"))
    u:press("<Esc>")
    u:eval([[rb.ui.restore("picker.provider")]])
    u:eval([[rb.ui.pickers.open("provider")]])
    assert.truthy(joined(u):find("Providers", 1, true))
    assert.equal(1, #requests(u, "ListProviders"))
  end)

  it("falls back to the built-in when a replacement raises", function()
    local u = ui([[rb.ui.replace("picker.provider", function() error("boom today") end)]])
    u:eval([[rb.ui.pickers.open("provider")]])
    local text = joined(u)
    assert.truthy(text:find("Providers", 1, true), text)
    assert.truthy(text:find("boom today", 1, true), "one notice names the failure")
  end)
end)
