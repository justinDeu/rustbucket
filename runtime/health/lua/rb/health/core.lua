-- The checks of the runtime itself: the config files, the plugins, code that
-- ran in the wrong VM, plugin options, project trust, providers and the
-- type stubs. The host reports the facts (`rb.diag`); what counts as a
-- problem is decided here, so it can be changed.
local M = {}

local first_line = require("rb.util.str").first_line

local function where(item)
  if item.file and item.line then
    return item.file .. ":" .. item.line .. ": "
  elseif item.file then
    return item.file .. ": "
  end
  return ""
end

local function facts_or_empty()
  local ok, facts = pcall(rb.diag.facts)
  return ok and facts or {}
end

---The config files that ran and the ones that failed, with the problems that
---belong to no plugin.
function M.config(h, facts)
  h.start("config")
  local files, errors = facts.files or {}, facts.errors or {}
  for _, path in ipairs(files) do
    h.ok("ran " .. path)
  end
  for _, failure in ipairs(errors) do
    h.error(
      failure.path .. ": " .. failure.message,
      "The file stopped where it failed and everything else loaded. Fix the line named above."
    )
  end
  for _, item in ipairs(facts.diagnostics or {}) do
    local text = where(item) .. item.message
    if item.severity == "error" then
      h.error(text)
    elseif item.severity == "warning" then
      h.warn(text)
    else
      h.info(text)
    end
  end
  if #files == 0 and #errors == 0 then
    h.info("no init.lua ran")
  end
end

local REASON_IS_A_PROBLEM = { "depend", "conflict", "api", "cycle", "manifest", "read" }

local function reason_is_a_problem(reason)
  reason = reason:lower()
  for _, word in ipairs(REASON_IS_A_PROBLEM) do
    if reason:find(word, 1, true) then
      return true
    end
  end
  return false
end

---Every plugin and runtime component: on, off with the reason, or failed.
function M.plugins(h, facts)
  h.start("plugins")
  local on = 0
  for _, plugin in ipairs(facts.plugins or {}) do
    local errors, warnings = {}, {}
    for _, item in ipairs(plugin.diagnostics or {}) do
      local text = where(item) .. item.message
      if item.severity == "error" then
        errors[#errors + 1] = text
      elseif item.severity == "warning" then
        warnings[#warnings + 1] = text
      end
    end
    local kind = plugin.origin and plugin.origin.kind or "?"
    local label = plugin.name .. " " .. (plugin.version or "") .. " (" .. kind .. ")"
    if #errors > 0 then
      for _, text in ipairs(errors) do
        h.error(plugin.name .. " failed: " .. text)
      end
    elseif plugin.enabled then
      on = on + 1
      h.ok(label)
    elseif plugin.disabled_reason and reason_is_a_problem(plugin.disabled_reason) then
      h.warn(plugin.name .. " is off: " .. plugin.disabled_reason)
    else
      h.info(plugin.name .. " is off" .. (plugin.disabled_reason and (": " .. plugin.disabled_reason) or ""))
    end
    for _, text in ipairs(warnings) do
      h.warn(plugin.name .. ": " .. text)
    end
  end
  h.info(on .. " enabled")
end

---Calls the namespaces of another VM took: code that ran in the wrong VM.
---`vm` names the VM this check runs in.
function M.inert(h, vm)
  h.start("wrong-vm calls (" .. vm .. ")")
  local calls = rb.diag.inert()
  if #calls == 0 then
    h.ok("no call reached a namespace of another VM")
    return
  end
  for _, call in ipairs(calls) do
    h.warn(
      string.format(
        "%s ran in the %s VM, which does not own it (called from %s, owner %s). It did nothing.",
        call.path,
        vm,
        call.source,
        call.owner
      ),
      "Guard it with `if rb.vm.kind == \"" .. call.vm .. "\" then ... end`, or move it where that VM loads it."
    )
  end
end

---Plugins whose manifest declares options but that register no setup in the
---VM of a half they ship. `halves` names the half this VM runs.
function M.setups(h, plugins, half, vm)
  h.start("plugin options (" .. vm .. ")")
  local registered = rb.diag.setups()
  local found = false
  for _, plugin in ipairs(plugins) do
    if plugin.enabled and plugin.declares_config and plugin.halves and plugin.halves[half] then
      found = true
      if not registered[plugin.name] then
        h.warn(
          plugin.name .. " declares options but registers no rb.plugin.setup in its " .. vm .. " half.",
          "Read them with rb.plugin.opts(), or register rb.plugin.setup(function(opts) ... end)."
        )
      end
    end
  end
  if not found then
    h.ok("no enabled plugin with options ships a " .. vm .. " half")
  end
end

local TRUST = {
  Unassessed = { "info", "the project was not looked at" },
  NoProjectCode = { "ok", "the project has no code that needs trust" },
  Trusted = { "ok", "the project is trusted" },
  ForThisRun = { "info", "the project is trusted for this run only" },
  Untrusted = {
    "warn",
    "the project has code you have not trusted: its .rustbucket files did not run",
    "Read them, then run `rustbucket trust` in the project.",
  },
  Changed = {
    "warn",
    "project code changed since you trusted it: its .rustbucket files did not run",
    "Read the changes, then run `rustbucket trust` in the project again.",
  },
  Unverifiable = {
    "warn",
    "the project code is too large or not plain files, so it cannot be trusted",
    "Remove what makes it large, or keep the project's code out of trust.",
  },
}

---The project's trust.
function M.trust(h, facts)
  h.start("project trust")
  local trust = facts.trust
  if not trust then
    h.info("this VM has no project")
    return
  end
  local row = TRUST[trust.state] or { "info", "trust state: " .. tostring(trust.state) }
  h[row[1]](row[2] .. (trust.root and trust.root ~= "" and (" (" .. trust.root .. ")") or ""), row[3])
  for _, item in ipairs(trust.items or {}) do
    h.info("project code: " .. item)
  end
end

---Providers: which have a credential. Never prints one.
function M.providers(h, host)
  h.start("providers")
  local providers = host.providers or {}
  if #providers == 0 then
    h.warn("no provider is registered", 'Add `rb.providers.register("zai-coding")` to init.lua.')
    return
  end
  for _, provider in ipairs(providers) do
    -- A provider that sends no credential has a JSON null detail.
    local detail = type(provider.detail) == "string" and provider.detail or "no credential needed"
    local text = provider.name .. " (" .. provider.kind .. "): " .. detail
    if provider.ok then
      h.ok(text)
    elseif provider.name == host.current then
      h.error(text .. ". It is the provider in use.", "Set the credential, or switch with /provider.")
    else
      h.warn(text)
    end
  end
end

---The type stubs the daemon writes against the build the daemon runs.
function M.types(h, host)
  h.start("type stubs")
  local types = host.types or {}
  local failed = types.error and ("The last attempt failed: " .. types.error) or nil
  if not types.present then
    if types.error then
      h.warn("the daemon could not write the type stubs to " .. tostring(types.dir), failed)
    else
      h.warn(
        "no type stubs in " .. tostring(types.dir),
        "The daemon writes them in the background when it starts. Either it has not started yet or it is still writing; if this stays, look in the daemon log."
      )
    end
  elseif host.version and types.version and host.version ~= types.version then
    h.warn(
      string.format("the stubs are from rustbucket %s and the daemon runs rustbucket %s", types.version, host.version),
      failed or "The daemon rewrites them in the background when it starts."
    )
  elseif not types.version then
    h.warn(
      "the stubs in " .. tostring(types.dir) .. " do not say which build wrote them",
      failed or "The daemon rewrites them in the background when it starts."
    )
  elseif types.error then
    h.warn(string.format("%d stub files from rustbucket %s in %s, but the daemon could not refresh them", types.files, types.version, types.dir), failed)
  else
    h.ok(string.format("%d stub files from rustbucket %s in %s", types.files, types.version, types.dir))
  end
end

---All the checks the daemon side makes.
---@param h table
function M.check(h)
  local facts = facts_or_empty()
  M.config(h, facts)
  M.plugins(h, facts)
  M.inert(h, rb.vm and rb.vm.kind or "session")
  M.setups(h, facts.plugins or {}, "session", "session")
  M.trust(h, facts)
  local ok, host = pcall(rb.diag.host)
  if ok then
    M.providers(h, host)
    M.types(h, host)
  else
    h.start("providers")
    h.error("the daemon could not report: " .. first_line(host))
  end
end

return M
