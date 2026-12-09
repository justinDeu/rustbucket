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

## Options

`rb.opt.providers = { enabled = true }`.
