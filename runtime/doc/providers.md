# providers

A runtime component. It registers the built-in provider catalog: known endpoints, kinds, model hints
and auth methods for `zai`, `zai-coding`, `openai-chatgpt`, `openai-platform`,
`synthetic` and `anthropic`.
Catalog entries are not usable until the user registers them, which is the
consent step:

```lua
rb.providers.register("zai-coding")
```

The module `rb.providers` returns `{ catalog }`, the entries it declared.

The catalog is declared in two VMs: each session's VM, and the daemon's VM,
where the entries you register from `init.lua` become the daemon-wide list the
pickers show before any session opens. Both halves require the same module.

## API keys for OpenAI Platform and Synthetic

Register only the accounts you want in your `init.lua`. Make the corresponding
variable available to the daemon. Each of these profiles uses Chat Completions.

| Register | Environment variable | Default model |
| --- | --- | --- |
| `rb.providers.register("openai-platform")` | `OPENAI_API_KEY` | `gpt-5.4-mini` |
| `rb.providers.register("synthetic")` | `SYNTHETIC_API_KEY` | `hf:zai-org/GLM-4.7-Flash` |

The [OpenAI API](https://developers.openai.com/api/docs/models/gpt-5.4-mini)
uses separate billing from ChatGPT sign-in (`openai-chatgpt`). The two
registrations are independent. A failed sign-in never selects the API key.
Only select models that support Chat Completions and tool calls. A general
account model list may include models intended for other APIs.

[Synthetic](https://dev.synthetic.new/docs/openai/chat-completions) accepts
full model IDs, including the `hf:` prefix. For a flat plan you can change
how Rust Bucket displays cost with
`rb.providers.register("synthetic", { billing = "subscription" })`.
This changes the display only. The account determines the actual charges.

## Reasoning levels for Chat Completions

Use `effort_names` when a Chat Completions endpoint accepts a
`reasoning_effort` field. The keys are Rustbucket levels (`off`, `low`,
`medium`, `high`, `xhigh`, `max`). The values are the strings the endpoint
accepts for this model.

```lua
rb.providers.add({
  name = "gateway",
  kind = "openai-compat",
  base_url = "https://gateway.example/v1",
  auth = rb.auth.env("GATEWAY_API_KEY"),
  default_model = "example-model",
  models = {
    ["example-model"] = {
      efforts = { "low", "medium", "high" },
      default_effort = "medium",
      effort_names = { low = "minimal", medium = "medium", high = "high" },
    },
  },
})
```

Rustbucket first applies the model's `efforts` and `thinking` limits. In
this example a child started with `effort = "low"` sends `"minimal"` and
one started with `effort = "max"` sends `"high"`. Unmapped levels omit
`reasoning_effort`. The same rules apply to resumed children and other
model calls. z.ai, ChatGPT sign-in and Anthropic keep their own reasoning
formats.

## Mutual TLS

An entry takes a `tls` table of PEM file paths, absolute or `~/...`.
`client_cert` is the certificate presented to an endpoint that requires
mutual TLS, chain after it, and `client_key` its unencrypted PKCS#8 key
(`BEGIN PRIVATE KEY`; `openssl pkcs8 -topk8 -nocrypt` converts another).
`ca_cert` adds roots, beside the system's, for an endpoint a private CA
signed.
The files are read when the provider's driver is built, and a bad one fails
that provider with the field and the path in the message.

Model requests can run in parallel without a limit by default. To cap one
provider, set `max_concurrent_requests` on its registration in your user
`init.lua`.

```lua
rb.providers.register("anthropic", { max_concurrent_requests = 4 })
```

All sessions, children and models using that provider in the daemon share
the limit. A slot is held until the response stream ends or is dropped.
Waiting on tools or a child holds no slot. Set zero or omit the field to
disable the limit. Reloading the daemon updates waiting requests and lets
active streams finish.

Set `rb.opt.transport.max_retry_delay_secs = 15` in `init.lua` to wait at
most 15 seconds between attempts, even when the provider asks for a minute.
Retry counts still apply. Zero disables retries. With no override, model
requests keep their 30-second backoff cap and report hints longer than
60 seconds instead of retrying. The global limit also caps the backoff for
small HTTP requests such as model lists.

Use `/reload` after editing the cap. An idle session uses it on the next
request without a daemon restart. A turn in progress keeps its original
retry settings, including any pending `Retry-After` wait. The session
picks up the new cap when that turn ends.

For model requests, a model's `transport` overrides its provider's, then
the global setting. `RUSTBUCKET_MAX_RETRY_DELAY_SECS` overrides all three.
To limit only one provider, put the setting in its registration.

```lua
rb.providers.register("anthropic", {
  transport = { max_retry_delay_secs = 15 },
})
```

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
