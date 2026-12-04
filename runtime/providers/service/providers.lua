-- Registers the built-in catalog in the daemon VM's registry, the one the
-- provider pickers read before any session opens. The module is the one the
-- session half requires (lua/rb/providers.lua).
require("rb.providers")
