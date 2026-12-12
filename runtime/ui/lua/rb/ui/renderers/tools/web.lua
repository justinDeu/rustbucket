-- The web family of the tool surface (`runtime/doc/surfaces.md`, "tool"):
-- `web_fetch`, whose header summary leads with the URL. Installs the
-- family's built-ins into the dispatch table the surface's init.lua owns:
-- `require("rb.ui.renderers.tools.web").install(M, dispatch, diff)`.

local M = {}

function M.install(T, dispatch, diff)
  dispatch.summary.web_search = function(input)
    if type(input) == "table" and type(input.query) == "string" then
      return T.truncate_chars(input.query, 160)
    end
  end

  -- The URL leads, then the question put to the page or the format asked
  -- for, so the header reads `Fetch  https://docs.rs/serde  ask: ...`.
  dispatch.summary.web_fetch = function(input)
    if type(input) ~= "table" then
      return nil
    end
    local url = input.url
    if type(url) ~= "string" or url == "" then
      return nil
    end
    local parts = { T.truncate_chars(url, 90) }
    if type(input.prompt) == "string" and input.prompt:match("%S") then
      parts[#parts + 1] = "ask: " .. T.truncate_chars((input.prompt:gsub("%s+", " ")), 60)
    elseif type(input.format) == "string" and input.format ~= ""
      and input.format ~= "markdown" then
      parts[#parts + 1] = "(" .. input.format .. ")"
    end
    return T.truncate_chars(table.concat(parts, "  "), 160)
  end
end

return M
