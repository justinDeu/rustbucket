-- Built-in provider CATALOG.
--
-- rustbucket's providers are configured as Lua code (the Neovim model). This
-- module declares the bundled defaults as *catalog* entries through
-- `rb.providers.catalog` — known endpoints, kinds, model hints, and the
-- supported auth method. The entries are data shipped in the binary, and
-- `rb.providers.builtin()` returns them. Catalog entries are NOT usable until
-- the user explicitly registers them (the consent moment, issue #82):
--
--   rb.providers.register("zai-coding")                     -- catalog defaults
--   rb.providers.register("zai-coding", { auth = rb.auth.env("ZAI_API_KEY") })
--   rb.providers.register("openai-chatgpt", { auth = rb.auth.oauth() })
--   rb.providers.register("mine", { auth = rb.auth.fn(function() return read_key() end) })
--   rb.providers.register("mine", { auth = function() return read_key() end })  -- same
--   rb.providers.register("zai", { auth = rb.auth.command{ argv = { "pass", "show", "zai" } } })
--
-- A function runs when a key is needed, not when this file loads, and again
-- after the endpoint rejects the key. It may wait, up to 10 seconds.
--
-- Any entry takes a `base_url` (a gateway or a local proxy, for every kind),
-- extra request `headers`, and for an OAuth provider an `auth_base_url`:
--
--   rb.providers.register("anthropic", {
--     base_url = "https://gateway.example/anthropic",
--     headers = { ["x-tenant"] = "acme" },
--   })
--
-- Providers fully declared by the user via `rb.providers.add`/`setup` count as
-- registered (they expressed intent). Inspect/extend the catalog from your own
-- `init.lua`:
--
--   require("rb.providers")          -- the catalog entries as `.catalog`
--   rb.providers.get("anthropic")    -- inspect a catalog entry
--
-- NOTE: an entry's `models` list is only an optional menu hint. The
-- authoritative model list + context windows are fetched at runtime into the
-- data dir (program-managed data), never hand-maintained here.

local catalog = rb.providers.builtin()
rb.providers.catalog(catalog)

return { catalog = catalog }
