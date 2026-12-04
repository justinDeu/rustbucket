-- Leave provider/model selection and credentials to the owner.
rb.opt.models = { registry = { fetch = false } }
rb.opt.permissions = { default_mode = 'regular' }
-- Auto remains the shipped separate reviewer, never an owner-consent bypass.
rb.opt.transport = { max_retries = 2, stream_idle_timeout_secs = 300 }
rb.opt.tools = { max_result_chars = 30000 }
rb.opt.turn = { max_continuations = 3 }
rb.opt.spawn = { max_concurrent = 3, max_depth = 2 }
rb.opt.compaction = { enabled = true, threshold = 0.85, keep_recent_tokens = 20000 }
rb.opt.dirs = { add = {} }
rb.opt.inject = { max_note_chars = 4000, max_call_chars = 16000,
  max_wakes_per_hour = 0, wake_clients = {} }
-- The runtime's own options: no plugin spec names them.
rb.opt.reminders = { date = true, files_max = 5 }
rb.opt.ui.group_agent_calls = true
rb.opt.ui.approval = { compact = true }
