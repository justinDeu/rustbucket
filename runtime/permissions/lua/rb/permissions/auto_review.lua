-- Defaults for opt-in reviewers. Replace this module or clone a mode's
-- auto_review table from init.lua to select an independent provider/model.
return {
  provider = "openai-chatgpt",
  model = "gpt-5.6-sol",
  policy = "Routine development in the workspace is authorized by default: builds, tests, local git, file changes, package metadata reads. Deny destructive or external actions the intent does not cover. Defer only when an irreversible or external action may or may not be intended.",
  trusted_environment = {},
  timeout_ms = 8000,
  max_input_bytes = 65536,
  max_output_tokens = 512,
  max_response_bytes = 4096,
  max_consecutive_denials = 3,
  max_total_denials = 20,
  max_provider_failures = 3,
  recent_calls = 12,
  -- How much reasoning the reviewer's model does before its verdict.
  -- `low` is the shipped default; `off` answers several times faster
  -- where the provider allows turning thinking off, at some verdict
  -- quality.
  effort = "low",
}
