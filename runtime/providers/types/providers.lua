---@meta
-- Provider options for rustbucket types. See runtime/doc/providers.md.

---@alias rb.ReasoningEffort "off"|"low"|"medium"|"high"|"xhigh"|"max"

---@class rb.providers.Model
---@field id? string In a models function each entry has an id.
---@field context_window? integer
---@field max_output_tokens? integer
---@field efforts? rb.ReasoningEffort[]
---@field default_effort? rb.ReasoningEffort
---@field effort_names? table<rb.ReasoningEffort, string> Chat Completions reasoning_effort values for the listed levels.
---@field thinking? "always"|"optional"|"never"
---@field modalities? { input: string[] }
---@field pricing? { input?: number, output?: number, cache_read?: number, cache_write?: number }
---@field transport? { max_retries?: integer, max_retry_delay_secs?: integer, stream_idle_timeout_secs?: integer }

---@class rb.providers.Options
---@field max_concurrent_requests? integer Concurrent model requests across the daemon for this provider. Zero or omitted means unlimited.
---@field models? string[]|table<string, rb.providers.Model>|(fun(list: rb.providers.Model[]): rb.providers.Model[]?)
---@field [string] any
