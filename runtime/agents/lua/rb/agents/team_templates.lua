-- Default team templates. Optional convenience over the runtime team API.

rb.team_template.register("solo", {
  label = "Solo",
  description = "One selected agent.",
  members = {
    { name = "worker", agent = "quick_task" },
  },
  policy = { concurrency = 1, failure = "fail_fast", shared_context = true },
})

rb.team_template.register("implementation", {
  label = "Implementation",
  description = "Plan, execute, review, verify.",
  lead = "planner",
  members = {
    { agent = "planner" },
    { agent = "executor", count = 2 },
    { agent = "reviewer" },
    { agent = "verifier" },
  },
  policy = { concurrency = 2, failure = "fail_fast", shared_context = true },
})

rb.team_template.register("research-plan", {
  label = "Research and Plan",
  description = "Explore the codebase, then draft a plan.",
  lead = "planner",
  members = {
    { agent = "explore" },
    { agent = "planner" },
  },
  policy = { concurrency = 2, failure = "fail_fast", shared_context = true },
})

rb.team_template.register("review-only", {
  label = "Review Only",
  description = "Reviewer plus verifier on existing work.",
  members = {
    { agent = "reviewer" },
    { agent = "verifier" },
  },
  policy = { concurrency = 2, failure = "collect", shared_context = true },
})

return { names = { "solo", "implementation", "research-plan", "review-only" } }
