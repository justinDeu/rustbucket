-- Default pipelines. Each node references an agent registered in catalog.lua.

rb.pipeline.register("explore-plan", {
  label = "Explore and Plan",
  inputs = { { name = "task", type = "string", required = true } },
  nodes = {
    explore = {
      agent = "explore",
      task = "Find files and constraints relevant to the task.",
    },
    plan = {
      agent = "planner",
      waits_for = { "explore" },
      task = "Draft an implementation plan from exploration findings.",
    },
  },
  policy = { concurrency = 2, failure = "fail_fast" },
})

rb.pipeline.register("implementation-review", {
  label = "Implementation Review",
  inputs = { { name = "task", type = "string", required = true } },
  nodes = {
    explore = {
      agent = "explore",
      task = "Map files and constraints for the requested change.",
    },
    implement = {
      agent = "executor",
      waits_for = { "explore" },
      task = "Apply the change. Read before write.",
    },
    review = {
      agent = "reviewer",
      waits_for = { "implement" },
      task = "Review the change for correctness and safety.",
    },
    verify = {
      agent = "verifier",
      waits_for = { "implement", "review" },
      task = "Run tests and report a verdict.",
    },
  },
  policy = { concurrency = 2, failure = "fail_fast" },
})

rb.pipeline.register("parallel-review", {
  label = "Parallel Review",
  inputs = { { name = "task", type = "string", required = true } },
  nodes = {
    implement = {
      agent = "executor",
      task = "Apply the change.",
    },
    review = {
      agent = "reviewer",
      waits_for = { "implement" },
      task = "Review the change.",
    },
    verify = {
      agent = "verifier",
      waits_for = { "implement" },
      task = "Run tests and report.",
    },
  },
  policy = { concurrency = 2, failure = "collect" },
})

return { names = { "explore-plan", "implementation-review", "parallel-review" } }
