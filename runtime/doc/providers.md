# providers

A runtime component. It registers the built-in provider catalog: known endpoints, kinds, model hints
and auth methods for `zai`, `zai-coding`, `openai-chatgpt` and `anthropic`.
Catalog entries are not usable until the user registers them, which is the
consent step:

```lua
rb.providers.register("zai-coding")
```

The module `rb.providers` returns `{ catalog }`, the entries it declared.

The catalog is declared in two VMs: each session's VM, and the daemon's VM,
where the entries you register from `init.lua` become the daemon-wide list the
pickers show before any session opens. Both halves require the same module.

## Options

`rb.opt.providers = { enabled = true }`.
