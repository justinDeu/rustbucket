-- rb.util: the helpers the runtime and plugins share. Each field is a module,
-- loaded on first use, so `rb.util.str.trim(s)` and `require("rb.util.str")`
-- reach the same table. Every module is plain Lua and works in the session VM
-- and in the UI VM.
return setmetatable({}, {
  __index = function(self, name)
    local ok, module = pcall(require, "rb.util." .. name)
    if not ok then
      return nil
    end
    rawset(self, name, module)
    return module
  end,
})
