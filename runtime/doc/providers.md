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

## Mutual TLS

An entry takes a `tls` table of PEM file paths, absolute or `~/...`.
`client_cert` is the certificate presented to an endpoint that requires
mutual TLS, chain after it, and `client_key` its unencrypted PKCS#8 key
(`BEGIN PRIVATE KEY`; `openssl pkcs8 -topk8 -nocrypt` converts another).
`ca_cert` adds roots, beside the system's, for an endpoint a private CA
signed.
The files are read when the provider's driver is built, and a bad one fails
that provider with the field and the path in the message.

```lua
rb.providers.register("anthropic", {
  base_url = "https://llm-proxy.corp.example",
  tls = { client_cert = "~/certs/me.pem", client_key = "~/certs/me.key" },
})
```

## The fake provider

The `fake` kind answers without a network, on a schedule you set, so you can
watch what a throttled or flaky endpoint does to a session. Each request takes
the next step of `options.schedule`:

| Step | The request |
|---|---|
| `"ok"` | answers with `options.reply` |
| an HTTP status, `429` or `"429"` (400 to 599) | fails as a response with that status. 429, 529, 5xx, 408 and 409 are retried, as from a real endpoint |
| `"reset"` | fails as a dropped connection, which is retried |

Past the end of the list every request answers, or with `cycle = true` the
list starts over. Every attempt counts, the retries included.
`options.retry_after` (seconds) is the `retry-after` a failing response
carries, so it sets the wait between retries. Without it the retries back off
from one second. An unknown key or a bad step fails the provider with its
name.

```lua
rb.providers.setup({
  -- Each turn waits through three 429s of 2 seconds, then gets its reply.
  flaky = {
    kind = "fake",
    default_model = "fake",
    options = { schedule = { 429, 429, 429, "ok" }, cycle = true, retry_after = 2 },
  },
  -- Every request is rate limited: the retries run out and the turn ends in
  -- the error.
  throttled = { kind = "fake", default_model = "fake", options = { schedule = { 429 }, cycle = true } },
  -- Every third request fails as a server error, then as a reset.
  shaky = {
    kind = "fake",
    default_model = "fake",
    options = { schedule = { "ok", "ok", 503, "ok", "ok", "reset" }, cycle = true },
  },
})
```

Pick one with `/model` or `rustbucket run --provider flaky`. The reply is
`options.reply`, by default a fixed sentence. The fake never calls a tool.

A host can script the fake instead (`rb_providers::fake::Script`): its
turns then take what the host queued, thinking, text, tool calls with any
arguments, failures with a `retry-after`, and a request with nothing queued
waits for more. Requests for model `fake-review` take the auto reviewer's
next verdict. `rb-harness` drives its sessions this way.

## Options

`rb.opt.providers = { enabled = true }`.
