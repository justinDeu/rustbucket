-- The system prompt's text. Rust assembles the bands and runs the probes;
-- what the model reads is defined here, as core sections at the runtime's
-- rank that your files replace or remove like any other section.

rb.plugin.setup(function(opts)
  require("rb.prompt").setup(opts)
end)
