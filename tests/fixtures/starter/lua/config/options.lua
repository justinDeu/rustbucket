rb.opt.models = {
  provider = 'zai-coding',
  default = 'zai-coding/glm-4.7',
  aliases = { small = { model = 'zai-coding/glm-4.5-air' } },
  reasoning_effort = 'medium',
  max_output_tokens = rb.json.null,
  registry = { fetch = true },
}
rb.opt.transport = { max_retries = 3, stream_idle_timeout_secs = 600 }
rb.opt.tools = { max_result_chars = 30000 }
rb.opt.turn = { max_continuations = 3 }
rb.opt.spawn = { max_turns = 100, max_depth = 3, max_worktrees = 4, fork_max_context = 0.6, isolation = { copy = { "target/", "node_modules/" } } }
rb.opt.compaction = {
  enabled = true, threshold = 0.85, keep_recent_tokens = 20000,
  model = rb.json.null,
}
rb.opt.snapshots = {
  enabled = true, max_files = 20000, max_bytes = 524288000, exclude = {},
}
rb.opt.dirs = { add = {} } -- no extra default roots; saved grants remain
rb.opt.inject = {
  max_note_chars = 4000, max_call_chars = 16000,
  max_wakes_per_hour = 60, wake_clients = {},
}
rb.opt.permissions = {
  default_mode = 'regular',
  modes = { auto = { reviewer = { max_attempts = 3 } } },
}
rb.opt.prompt = { max_total_bytes = 131072, remove = {} }
rb.opt.ui.theme = { name = 'tokyo-night' }
rb.opt.ui.mouse = { enabled = true }
