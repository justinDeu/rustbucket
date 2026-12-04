-- Notes about what changed under the model's feet: the date, the permission
-- mode, the model, files it read, and instruction files of directories it
-- walks into. Each is a module with its own switch. Every module hands the
-- seam facts and the seam does the rest: caps, dedup, storage, rendering.

local modules = { "date", "mode", "model", "files", "nested" }

rb.plugin.setup(function(opts)
  for _, name in ipairs(modules) do
    if opts[name] then
      require("rb.reminders." .. name).install(opts)
    end
  end
end)
