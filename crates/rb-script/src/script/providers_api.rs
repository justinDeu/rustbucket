//! The `rb.providers` and `rb.auth` Lua namespaces over a
//! [`ProviderRegistry`].

use super::providers_models;
use anyhow::{Result, anyhow};
use mlua::{Lua, Table, Value};
use rb_providers::config::{
    AuthMethod, DEFAULT_COMMAND_CACHE_SECS, KeyFunction, ProviderBilling, ProviderConfig,
    ProviderKind, ProviderRegistry, ProviderSource, ProviderTls, RegistryFilter, builtin_catalog,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Register the `rb.providers` and `rb.auth` namespaces on `lua`, backed by
/// `registry`.
///
/// `rb.providers`:
/// - `catalog({ [name] = spec, ... })` — declare catalog entries (built-ins).
///   Catalog entries are known endpoints/auth hints, NOT usable until
///   registered. Used by the `providers` plugin; not intended for user config.
/// - `register(name, opts?)` — register a catalog entry (the consent moment).
///   `opts.auth` overrides the catalog default; `opts.default_model` /
///   `opts.base_url` / `opts.models` override those fields. `models` is a
///   list of names, a map of model id to metadata
///   (see [`providers_models`]) or a function over the merged list.
/// - `add(spec)` — fully declare + register a provider (needs `name`).
/// - `setup({ [name] = spec, ... })` — bulk declare + register.
/// - `list()` — array of registered provider names.
/// - `get(name)` — provider spec table, or `nil`.
/// - `builtin()` — the bundled catalog as `{ [name] = spec, ... }`, the shape
///   `catalog` takes. The `providers` plugin declares the built-ins with it.
///
/// `rb.auth`:
/// - `env(var)` / `oauth()` / `stored()` — typed auth markers passed as
///   `opts.auth` / `spec.auth`.
/// - `fn(f)` — a key function. It runs when a key is needed, never at
///   registration, and again after the endpoint rejected the key. A plain Lua
///   function passed as `auth` is the same.
/// - `command{ argv, cache_secs }` — a helper command that prints the key.
pub fn register_rb_providers(
    lua: &Lua,
    registry: &Arc<Mutex<ProviderRegistry>>,
) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    register_rb_auth(lua, &rb)?;
    let providers = lua.create_table()?;
    // The built-in catalog is there before any file runs: the user's
    // init.lua runs before the plugins and registers from it.
    {
        let mut locked = registry.lock().map_err(lock_err)?;
        for cfg in builtin_catalog() {
            if locked.get(&cfg.name).is_none() {
                locked.upsert(cfg);
            }
        }
    }

    // rb.providers.catalog(map) — declare catalog (unregistered) entries.
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, map: Table| {
            let keys = KeyFunctions::new(lua);
            let mut locked = reg.lock().map_err(lock_err)?;
            for pair in map.pairs::<String, Table>() {
                let (name, spec) = pair?;
                // A catalog entry never takes the place of one the user
                // registered already.
                if locked.get(&name).is_some_and(|cfg| cfg.registered) {
                    continue;
                }
                let cfg = table_to_provider(&keys, &name, &spec, false).map_err(rt_err)?;
                locked.upsert(cfg);
            }
            Ok(())
        })?;
        providers.set("catalog", f)?;
    }

    // rb.providers.register(name, opts?) — the consent moment.
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, args: (String, Option<Table>)| {
            let keys = KeyFunctions::new(lua);
            let (name, opts) = args;
            let mut locked = reg.lock().map_err(lock_err)?;
            let mut cfg = locked.get(&name).cloned().ok_or_else(|| {
                rt_err(format!(
                    "rb.providers.register: unknown provider {name:?} — it is not in the \
                     built-in catalog. Declare it with rb.providers.add{{ name = {name:?}, \
                     kind = ..., default_model = ... }} instead."
                ))
            })?;
            if let Some(opts) = opts {
                let auth_val: Value = opts.get("auth").map_err(mlua_err).map_err(rt_err)?;
                if let Some(auth) = auth_from_marker(&keys, &auth_val).map_err(rt_err)? {
                    cfg.auth = auth;
                }
                if let Some(dm) = opts.get::<Option<String>>("default_model").ok().flatten() {
                    cfg.default_model = dm;
                }
                if let Some(bu) = opts.get::<Option<String>>("base_url").ok().flatten() {
                    cfg.base_url = Some(bu);
                }
                let mut notes = Vec::new();
                if let Some(models) =
                    providers_models::models_option(&opts, &mut notes).map_err(rt_err)?
                {
                    providers_models::apply(lua, &mut cfg, models);
                }
                if let Some(limit) = concurrency_field(&opts).map_err(rt_err)? {
                    cfg.max_concurrent_requests = Some(limit);
                }
                if let Some(limits) = transport_field(&opts, &mut notes) {
                    cfg.transport = limits;
                }
                providers_models::report(lua, notes);
                if let Some(billing) = opts.get::<Option<String>>("billing").ok().flatten() {
                    cfg.billing = ProviderBilling::parse(&billing).map_err(rt_err)?;
                }
                if let Some(headers) = string_map_field(&opts, "headers").map_err(rt_err)? {
                    cfg.headers = headers;
                }
                if let Some(url) = opts.get::<Option<String>>("auth_base_url").ok().flatten() {
                    cfg.auth_base_url = Some(url);
                }
                if let Some(tls) = tls_field(&opts).map_err(rt_err)? {
                    cfg.tls = tls;
                }
                if let Some(options) = options_field(&opts).map_err(rt_err)? {
                    cfg.options = options;
                }
            }
            cfg.registered = true;
            cfg.source = ProviderSource::Lua;
            locked.upsert(cfg);
            Ok(())
        })?;
        providers.set("register", f)?;
    }

    // rb.providers.setup(map) — user bulk declare + register.
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, map: Table| {
            let keys = KeyFunctions::new(lua);
            let mut locked = reg.lock().map_err(lock_err)?;
            for pair in map.pairs::<String, Table>() {
                let (name, spec) = pair?;
                let cfg = table_to_provider(&keys, &name, &spec, true).map_err(rt_err)?;
                locked.upsert(cfg);
            }
            Ok(())
        })?;
        providers.set("setup", f)?;
    }

    // rb.providers.add(spec)
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, spec: Table| {
            let keys = KeyFunctions::new(lua);
            let name: String = spec
                .get::<Option<String>>("name")
                .ok()
                .flatten()
                .ok_or_else(|| {
                    mlua::Error::RuntimeError("rb.providers.add: spec needs a `name`".to_string())
                })?;
            let cfg = table_to_provider(&keys, &name, &spec, true).map_err(rt_err)?;
            let value = provider_to_table(lua, &cfg).map_err(rt_err)?;
            reg.lock().map_err(lock_err)?.upsert(cfg);
            Ok(value)
        })?;
        providers.set("add", f)?;
    }

    // rb.providers.list()
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, ()| {
            let locked = reg.lock().map_err(lock_err)?;
            let tbl = lua.create_table()?;
            for (i, name) in locked.names().into_iter().enumerate() {
                tbl.set(i + 1, name)?;
            }
            Ok(tbl)
        })?;
        providers.set("list", f)?;
    }

    // rb.providers.get(name) -> table | nil
    {
        let reg = registry.clone();
        let f = lua.create_function(move |lua, name: String| {
            let cfg = {
                let locked = reg.lock().map_err(lock_err)?;
                locked.get(&name).cloned()
            };
            match cfg {
                Some(cfg) => Ok(Some(provider_to_table(lua, &cfg).map_err(rt_err)?)),
                None => Ok(None),
            }
        })?;
        providers.set("get", f)?;
    }

    // rb.providers.builtin() -> { [name] = spec, ... }
    {
        let f = lua.create_function(|lua, ()| {
            let tbl = lua.create_table()?;
            for cfg in builtin_catalog() {
                let spec = provider_to_table(lua, &cfg).map_err(rt_err)?;
                tbl.set(cfg.name, spec)?;
            }
            Ok(tbl)
        })?;
        providers.set("builtin", f)?;
    }

    rb.set("providers", providers)?;
    Ok(())
}

/// Register the `rb.auth` namespace: typed auth-method constructors returning
/// tagged marker tables that [`auth_from_marker`] interprets.
fn register_rb_auth(lua: &Lua, rb: &Table) -> mlua::Result<()> {
    let auth = lua.create_table()?;

    // rb.auth.env(var) -> { __rb_auth = "env", var = var }
    let env = lua.create_function(|lua, var: String| {
        let t = lua.create_table()?;
        t.set("__rb_auth", "env")?;
        t.set("var", var)?;
        Ok(t)
    })?;
    auth.set("env", env)?;

    // rb.auth.oauth() -> { __rb_auth = "oauth" }
    let oauth = lua.create_function(|lua, ()| {
        let t = lua.create_table()?;
        t.set("__rb_auth", "oauth")?;
        Ok(t)
    })?;
    auth.set("oauth", oauth)?;

    // rb.auth.stored() -> { __rb_auth = "stored" } — use the app-stored key.
    let stored = lua.create_function(|lua, ()| {
        let t = lua.create_table()?;
        t.set("__rb_auth", "stored")?;
        Ok(t)
    })?;
    auth.set("stored", stored)?;

    // rb.auth.fn(f) -> a marker for a key a function returns. The function
    // runs when a key is needed, not here.
    let key_fn = lua.create_function(|lua, function: mlua::Function| {
        let t = lua.create_table()?;
        t.set("__rb_auth", "fn")?;
        t.set("fn", function)?;
        Ok(t)
    })?;
    auth.set("fn", key_fn)?;

    // rb.auth.command({ argv = {...}, cache_secs = 300 }) -> a marker for a
    // key a helper command prints. The command runs when a key is needed,
    // not here.
    let command = lua.create_function(|lua, spec: Table| {
        let argv = string_array_field(&spec, "argv")
            .map_err(rt_err)?
            .ok_or_else(|| {
                rt_err("rb.auth.command needs `argv`, the program and its arguments".to_string())
            })?;
        if argv.is_empty() {
            return Err(rt_err("rb.auth.command: `argv` is empty".to_string()));
        }
        let cache_secs = spec
            .get::<Option<u64>>("cache_secs")
            .map_err(mlua_err)
            .map_err(rt_err)?
            .unwrap_or(DEFAULT_COMMAND_CACHE_SECS);
        let t = lua.create_table()?;
        t.set("__rb_auth", "command")?;
        t.set("argv", argv)?;
        t.set("cache_secs", cache_secs)?;
        Ok(t)
    })?;
    auth.set("command", command)?;

    rb.set("auth", auth)?;
    Ok(())
}

/// How long a key function may run.
const KEY_FUNCTION_BUDGET: Duration = rb_providers::credential::KEY_BUDGET;

/// What turns a Lua function into a [`KeyFunction`] that outlives the call
/// that declared it.
struct KeyFunctions<'a> {
    lua: &'a Lua,
}

impl<'a> KeyFunctions<'a> {
    fn new(lua: &'a Lua) -> Self {
        Self { lua }
    }

    /// The function, called on demand. It holds the VM weakly: a VM that is
    /// gone makes the call fail, and a registry that lives in the VM does
    /// not keep it alive through a cycle. The host that owns the VM decides
    /// how long functions keep working.
    fn key_function(&self, function: mlua::Function) -> KeyFunction {
        let lua = self.lua.weak();
        KeyFunction::new(move || call_key_function(&lua, &function, KEY_FUNCTION_BUDGET))
    }
}

/// Call a key function under `budget` and take its result as the key. A VM
/// busy with a callback makes this wait: Lua runs one thread at a time, and
/// the budget is this thread's own.
fn call_key_function(
    lua: &mlua::WeakLua,
    function: &mlua::Function,
    budget: Duration,
) -> Result<String, String> {
    let lua = lua
        .try_upgrade()
        .ok_or("the Lua state that holds the credential function is gone")?;
    let value: Value = rb_lua::deadline::with_budget(
        &lua,
        budget,
        "the credential function ran past its time budget",
        || function.call::<Value>(()),
    )
    .map_err(|error| {
        // A Lua error carries a traceback. The first line says what happened.
        let text = error.to_string();
        format!(
            "the credential function failed: {}",
            text.lines().next().unwrap_or_default()
        )
    })?;
    match value {
        Value::String(key) => key
            .to_str()
            .map(|key| key.to_string())
            .map_err(|_| "the credential function returned text that is not UTF-8".to_string()),
        other => Err(format!(
            "the credential function must return the key as a string, not {}",
            other.type_name()
        )),
    }
}

/// Interpret an explicit `auth` value: a `rb.auth.*` marker table, a plain Lua
/// function returning the key string, or `nil`. Returns `None` for `nil` so the
/// caller can fall back (catalog default on register, or `api_key_env` /
/// kind-inference on full declaration).
///
/// A function is not called here. It becomes an [`AuthMethod::Function`] that
/// calls it when a key is needed, so a slow or failing function never delays or
/// breaks loading `init.lua`, and a key that rotated is read again.
fn auth_from_marker(keys: &KeyFunctions, value: &Value) -> Result<Option<AuthMethod>> {
    match value {
        Value::Nil => Ok(None),
        Value::Table(t) => {
            let tag: Option<String> = t.get::<Option<String>>("__rb_auth").ok().flatten();
            match tag.as_deref() {
                Some("env") => {
                    let var: String = t
                        .get::<Option<String>>("var")
                        .ok()
                        .flatten()
                        .ok_or_else(|| anyhow!("rb.auth.env requires a variable name"))?;
                    Ok(Some(AuthMethod::Env { var }))
                }
                Some("oauth") => Ok(Some(AuthMethod::OAuth)),
                Some("fn") => {
                    let function: mlua::Function = t.get("fn").map_err(mlua_err)?;
                    Ok(Some(function_auth(keys, function)))
                }
                Some("command") => {
                    let argv = string_array_field(t, "argv")?.unwrap_or_default();
                    let cache_secs = t
                        .get::<Option<u64>>("cache_secs")
                        .ok()
                        .flatten()
                        .unwrap_or(DEFAULT_COMMAND_CACHE_SECS);
                    Ok(Some(AuthMethod::Command { argv, cache_secs }))
                }
                Some("stored") => Ok(Some(AuthMethod::Stored { resolved: None })),
                _ => Err(anyhow!(
                    "invalid `auth` table: use rb.auth.env(var), rb.auth.oauth(), \
                     rb.auth.stored(), rb.auth.fn(function), rb.auth.command{{ argv = ... }}, \
                     or a function"
                )),
            }
        }
        Value::Function(function) => Ok(Some(function_auth(keys, function.clone()))),
        other => Err(anyhow!(
            "`auth` must be a table, function, or nil (got {})",
            other.type_name()
        )),
    }
}

fn function_auth(keys: &KeyFunctions, function: mlua::Function) -> AuthMethod {
    AuthMethod::Function {
        call: Some(keys.key_function(function)),
    }
}

/// Read an optional string-array field (e.g. `models`) from a Lua spec.
fn string_array_field(spec: &Table, key: &str) -> Result<Option<Vec<String>>> {
    match spec.get::<Value>(key).map_err(mlua_err)? {
        Value::Nil => Ok(None),
        Value::Table(arr) => {
            let mut v = Vec::new();
            for entry in arr.sequence_values::<String>() {
                v.push(entry.map_err(mlua_err)?);
            }
            Ok(Some(v))
        }
        other => Err(anyhow!(
            "`{}` must be an array, got {:?}",
            key,
            other.type_name()
        )),
    }
}

/// Build a [`ProviderConfig`] from a Lua spec table. `name` is taken from the
/// surrounding context (the map key, or `add`'s `name` field). `registered`
/// marks whether this declaration counts as explicit user intent (catalog vs
/// setup/add).
fn table_to_provider(
    keys: &KeyFunctions,
    name: &str,
    spec: &Table,
    registered: bool,
) -> Result<ProviderConfig> {
    let kind_str: String = spec
        .get::<Option<String>>("kind")
        .ok()
        .flatten()
        .ok_or_else(|| anyhow!("provider {:?} missing required `kind`", name))?;
    let kind = ProviderKind::parse(&kind_str)?;

    let base_url: Option<String> = spec.get::<Option<String>>("base_url").ok().flatten();

    // Auth precedence: explicit `auth` (rb.auth.* marker or function), else the
    // back-compat `api_key_env` string, else infer from kind (codex → OAuth).
    let auth = match auth_from_marker(keys, &spec.get::<Value>("auth").map_err(mlua_err)?)? {
        Some(a) => a,
        None => match spec.get::<Option<String>>("api_key_env").ok().flatten() {
            Some(var) => AuthMethod::Env { var },
            None if kind == ProviderKind::OPENAI_CODEX => AuthMethod::OAuth,
            None => AuthMethod::None,
        },
    };

    let default_model: String = spec
        .get::<Option<String>>("default_model")
        .ok()
        .flatten()
        .ok_or_else(|| anyhow!("provider {:?} missing required `default_model`", name))?;

    let mut notes = Vec::new();
    let models = providers_models::models_option(spec, &mut notes)?;

    let registry_filter = registry_filter_field(spec)?;

    let billing = match spec.get::<Option<String>>("billing").map_err(mlua_err)? {
        Some(s) => ProviderBilling::parse(&s)?,
        None => ProviderBilling::default(),
    };

    let headers = string_map_field(spec, "headers")?.unwrap_or_default();
    let transport = transport_field(spec, &mut notes).unwrap_or_default();
    let auth_base_url: Option<String> = spec.get::<Option<String>>("auth_base_url").ok().flatten();
    let tls = tls_field(spec)?.unwrap_or_default();
    let options = options_field(spec)?.unwrap_or_default();

    let source = if registered {
        ProviderSource::Lua
    } else {
        ProviderSource::Catalog
    };

    let mut cfg = ProviderConfig {
        name: name.to_string(),
        kind,
        base_url,
        auth,
        default_model,
        models: Vec::new(),
        registered,
        source,
        registry_filter,
        billing,
        headers,
        auth_base_url,
        max_concurrent_requests: concurrency_field(spec)?,
        model_overrides: Default::default(),
        transport,
        tls,
        options,
    };
    if let Some(models) = models {
        providers_models::apply(keys.lua, &mut cfg, models);
    }
    providers_models::report(keys.lua, notes);
    Ok(cfg)
}

fn concurrency_field(spec: &Table) -> Result<Option<usize>> {
    if spec.contains_key("max_concurrent").map_err(mlua_err)? {
        return Err(anyhow!(
            "unknown provider option max_concurrent, use max_concurrent_requests"
        ));
    }
    match spec
        .get::<Value>("max_concurrent_requests")
        .map_err(mlua_err)?
    {
        Value::Nil => Ok(None),
        Value::Integer(n) if (0..=65535).contains(&n) => Ok(Some(n as usize)),
        _ => Err(anyhow!(
            "max_concurrent_requests must be an integer in 0..65535"
        )),
    }
}

/// Read the optional `transport` table of a provider spec. A bad one is
/// dropped and its message pushed to `notes`: the rest of the spec still
/// applies.
fn transport_field(spec: &Table, notes: &mut Vec<String>) -> Option<rb_providers::TransportLimits> {
    let value = spec.get::<Value>("transport").ok()?;
    if matches!(value, Value::Nil) {
        return None;
    }
    providers_models::transport("transport", &value, notes)
}

/// Read the optional `options` table: settings only the entry's kind reads,
/// kept as JSON for its factory to check.
fn options_field(spec: &Table) -> Result<Option<serde_json::Value>> {
    match spec.get::<Value>("options").map_err(mlua_err)? {
        Value::Nil => Ok(None),
        value @ Value::Table(_) => Ok(Some(rb_lua::json::from_lua(&value).map_err(mlua_err)?)),
        other => Err(anyhow!(
            "`options` must be a table, got {}",
            other.type_name()
        )),
    }
}

/// Read an optional table of string pairs (`headers`) from a Lua spec.
/// Read the optional `tls` table: `client_cert`, `client_key` and `ca_cert`,
/// each a path. Another key is an error, so a typo never drops a certificate.
fn tls_field(spec: &Table) -> Result<Option<ProviderTls>> {
    let tls = match spec.get::<Value>("tls").map_err(mlua_err)? {
        Value::Nil => return Ok(None),
        Value::Table(tls) => tls,
        other => return Err(anyhow!("`tls` must be a table, got {}", other.type_name())),
    };
    let mut out = ProviderTls::default();
    for pair in tls.pairs::<String, Value>() {
        let (key, value) = pair.map_err(mlua_err)?;
        let slot = match key.as_str() {
            "client_cert" => &mut out.client_cert,
            "client_key" => &mut out.client_key,
            "ca_cert" => &mut out.ca_cert,
            other => {
                return Err(anyhow!(
                    "tls.{other}: unknown key (known: client_cert, client_key, ca_cert)"
                ));
            }
        };
        match value {
            Value::String(path) => *slot = Some(path.to_str().map_err(mlua_err)?.to_string()),
            other => {
                return Err(anyhow!(
                    "tls.{key} must be a path, got {}",
                    other.type_name()
                ));
            }
        }
    }
    Ok(Some(out))
}

fn string_map_field(
    spec: &Table,
    key: &str,
) -> Result<Option<std::collections::BTreeMap<String, String>>> {
    match spec.get::<Value>(key).map_err(mlua_err)? {
        Value::Nil => Ok(None),
        Value::Table(t) => {
            let mut map = std::collections::BTreeMap::new();
            for pair in t.pairs::<String, String>() {
                let (name, value) = pair.map_err(mlua_err)?;
                map.insert(name, value);
            }
            Ok(Some(map))
        }
        other => Err(anyhow!(
            "`{}` must be a table of strings, got {:?}",
            key,
            other.type_name()
        )),
    }
}

/// Read the optional `registry_filter` spec (`{ prefixes = {...}, suffixes =
/// {...} }`) from a Lua provider table. Returns `None` when absent or when the
/// table declares no rules, so an empty filter never silently drops every
/// registry model.
fn registry_filter_field(spec: &Table) -> Result<Option<RegistryFilter>> {
    match spec.get::<Value>("registry_filter").map_err(mlua_err)? {
        Value::Nil => Ok(None),
        Value::Table(t) => {
            let filter = RegistryFilter {
                prefixes: string_array_field(&t, "prefixes")?.unwrap_or_default(),
                suffixes: string_array_field(&t, "suffixes")?.unwrap_or_default(),
                substrings: string_array_field(&t, "substrings")?.unwrap_or_default(),
            };
            Ok((!filter.is_empty()).then_some(filter))
        }
        other => Err(anyhow!(
            "`registry_filter` must be a table with `prefixes`/`suffixes`/`substrings` arrays, got {:?}",
            other.type_name()
        )),
    }
}

/// Serialise a [`ProviderConfig`] back into a Lua table (for `get`/`add`). The
/// auth method round-trips as a `rb.auth.*`-shaped marker; `api_key_env` is
/// also set for env auth so back-compat readers keep working. A key function is
/// never exposed — only its method tag.
fn provider_to_table(lua: &Lua, cfg: &ProviderConfig) -> Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set("name", cfg.name.clone())?;
    tbl.set("kind", cfg.kind.to_string())?;
    if let Some(url) = &cfg.base_url {
        tbl.set("base_url", url.clone())?;
    }
    if let Some(url) = &cfg.auth_base_url {
        tbl.set("auth_base_url", url.clone())?;
    }
    if !cfg.tls.is_empty() {
        let tls = lua.create_table()?;
        tls.set("client_cert", cfg.tls.client_cert.clone())?;
        tls.set("client_key", cfg.tls.client_key.clone())?;
        tls.set("ca_cert", cfg.tls.ca_cert.clone())?;
        tbl.set("tls", tls)?;
    }
    if !cfg.options.is_null() {
        tbl.set("options", rb_lua::json::to_lua(lua, &cfg.options)?)?;
    }
    if !cfg.headers.is_empty() {
        let headers = lua.create_table()?;
        for (name, value) in &cfg.headers {
            headers.set(name.clone(), value.clone())?;
        }
        tbl.set("headers", headers)?;
    }
    let auth_tbl = lua.create_table()?;
    match &cfg.auth {
        AuthMethod::Env { var } => {
            auth_tbl.set("__rb_auth", "env")?;
            auth_tbl.set("var", var.clone())?;
            tbl.set("api_key_env", var.clone())?;
        }
        AuthMethod::OAuth => {
            auth_tbl.set("__rb_auth", "oauth")?;
        }
        AuthMethod::Function { .. } => {
            auth_tbl.set("__rb_auth", "function")?;
        }
        AuthMethod::Stored { .. } => {
            auth_tbl.set("__rb_auth", "stored")?;
        }
        AuthMethod::Command { argv, cache_secs } => {
            auth_tbl.set("__rb_auth", "command")?;
            auth_tbl.set("argv", argv.clone())?;
            auth_tbl.set("cache_secs", *cache_secs)?;
        }
        AuthMethod::None => {
            auth_tbl.set("__rb_auth", "none")?;
        }
    }
    tbl.set("auth", auth_tbl)?;
    tbl.set("registered", cfg.registered)?;
    tbl.set("billing", cfg.billing.as_str())?;
    tbl.set("max_concurrent_requests", cfg.max_concurrent_requests)?;
    if !cfg.transport.is_empty() {
        tbl.set(
            "transport",
            providers_models::transport_table(lua, &cfg.transport)?,
        )?;
    }
    tbl.set("default_model", cfg.default_model.clone())?;
    let models = lua.create_table()?;
    for (i, m) in cfg.models.iter().enumerate() {
        models.set(i + 1, m.clone())?;
    }
    tbl.set("models", models)?;
    if let Some(filter) = &cfg.registry_filter {
        let ftbl = lua.create_table()?;
        let prefixes = lua.create_table()?;
        for (i, p) in filter.prefixes.iter().enumerate() {
            prefixes.set(i + 1, p.clone())?;
        }
        let suffixes = lua.create_table()?;
        for (i, s) in filter.suffixes.iter().enumerate() {
            suffixes.set(i + 1, s.clone())?;
        }
        let substrings = lua.create_table()?;
        for (i, s) in filter.substrings.iter().enumerate() {
            substrings.set(i + 1, s.clone())?;
        }
        ftbl.set("prefixes", prefixes)?;
        ftbl.set("suffixes", suffixes)?;
        ftbl.set("substrings", substrings)?;
        tbl.set("registry_filter", ftbl)?;
    }
    Ok(tbl)
}

fn mlua_err(e: mlua::Error) -> anyhow::Error {
    anyhow::Error::from(e)
}

/// Convert any displayable error into an `mlua::Error` (for use inside Lua
/// callbacks, which return `mlua::Result`).
fn rt_err<E: std::fmt::Display>(e: E) -> mlua::Error {
    mlua::Error::RuntimeError(e.to_string())
}

fn lock_err(e: std::sync::PoisonError<std::sync::MutexGuard<'_, ProviderRegistry>>) -> mlua::Error {
    mlua::Error::RuntimeError(format!("provider registry lock poisoned: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDERS_MODULE: &str =
        include_str!("../../../../runtime/providers/lua/rb/providers.lua");

    /// Minimal Lua VM with `rb.providers` registered and the bundled built-in
    /// providers loaded — mirrors how built-ins resolve, without the other
    /// bundled plugins.
    fn vm_with_builtin_providers() -> (Lua, Arc<Mutex<ProviderRegistry>>) {
        let lua = Lua::new();
        let registry = Arc::new(Mutex::new(ProviderRegistry::new()));
        register_rb_providers(&lua, &registry).expect("register rb.providers");
        lua.load(PROVIDERS_MODULE)
            .set_name("runtime/providers/lua/rb/providers.lua")
            .exec()
            .expect("load built-in providers");
        (lua, registry)
    }

    #[test]
    fn provider_setup_overrides_by_name() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            rb.providers.setup({
              anthropic = { kind = "anthropic", default_model = "claude-opus-4-7" },
            })
        "#,
        )
        .exec()
        .expect("override anthropic");

        let providers = registry.lock().unwrap().all();
        let anthropic = providers.iter().find(|p| p.name == "anthropic").unwrap();
        assert_eq!(anthropic.default_model, "claude-opus-4-7");
        // override replaced the whole entry: models reset to the override's
        assert!(anthropic.models.is_empty());
        // count unchanged — override-by-name, not append
        assert_eq!(providers.len(), builtin_catalog().len());
    }

    #[test]
    fn provider_add_appends_new_name() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            rb.providers.add({
              name = "mine",
              kind = "openai-compat",
              base_url = "https://example.test/v1",
              api_key_env = "MINE_API_KEY",
              default_model = "m-1",
              models = { "m-1", "m-2" },
            })
        "#,
        )
        .exec()
        .expect("add mine");

        let providers = registry.lock().unwrap().all();
        assert_eq!(
            providers.len(),
            builtin_catalog().len() + 1,
            "new name appended"
        );
        let mine = providers.iter().find(|p| p.name == "mine").unwrap();
        assert_eq!(mine.kind, ProviderKind::OPENAI_COMPAT);
        assert_eq!(mine.base_url.as_deref(), Some("https://example.test/v1"));
        assert_eq!(mine.api_key_env(), Some("MINE_API_KEY"));
        assert_eq!(mine.models, vec!["m-1".to_string(), "m-2".to_string()]);
    }

    #[test]
    fn provider_list_and_get_round_trip() {
        let (lua, registry) = vm_with_builtin_providers();
        let mut names = registry.lock().unwrap().names();
        names.sort_unstable();
        let mut expected: Vec<_> = builtin_catalog().into_iter().map(|p| p.name).collect();
        expected.sort_unstable();
        assert_eq!(names, expected);

        // get() returns the registered spec.
        let zai = registry.lock().unwrap().get("zai").unwrap().clone();
        assert_eq!(zai.default_model, "glm-4.5-air");

        // rb.providers.get via Lua returns a table.
        let got: Table = lua
            .load(r#"return rb.providers.get("anthropic")"#)
            .eval()
            .expect("rb.providers.get");
        let model: String = got.get("default_model").unwrap();
        assert_eq!(model, "claude-sonnet-4-5");

        // unknown provider -> nil
        let is_nil: bool = lua
            .load(r#"return rb.providers.get("nope") == nil"#)
            .eval()
            .expect("rb.providers.get nil");
        assert!(is_nil);
    }

    #[test]
    fn catalog_entries_start_unregistered() {
        let (_lua, registry) = vm_with_builtin_providers();
        let locked = registry.lock().unwrap();
        for entry in builtin_catalog() {
            let name = &entry.name;
            let cfg = locked.get(name).expect("catalog entry present");
            assert!(
                !cfg.registered,
                "built-in {name} must be catalog-only until registered"
            );
        }
    }

    #[test]
    fn register_marks_registered_and_keeps_catalog_defaults() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(r#"rb.providers.register("zai-coding")"#)
            .exec()
            .expect("register zai-coding");

        let cfg = registry.lock().unwrap().get("zai-coding").unwrap().clone();
        assert!(cfg.registered, "register() must set registered");
        // Catalog defaults preserved.
        assert_eq!(
            cfg.base_url.as_deref(),
            Some("https://api.z.ai/api/coding/paas/v4")
        );
        assert_eq!(cfg.default_model, "glm-4.7");
        assert!(
            matches!(&cfg.auth, AuthMethod::Env { var } if var == "ZAI_API_KEY"),
            "catalog auth default preserved, got {:?}",
            cfg.auth
        );
        // Other built-ins stay catalog-only.
        assert!(!registry.lock().unwrap().get("zai").unwrap().registered);
    }

    #[test]
    fn register_overrides_auth_and_default_model() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            rb.providers.register("anthropic", {
              auth = rb.auth.oauth(),
              default_model = "claude-opus-4-7",
            })
        "#,
        )
        .exec()
        .expect("register anthropic with overrides");

        let cfg = registry.lock().unwrap().get("anthropic").unwrap().clone();
        assert!(cfg.registered);
        assert!(
            matches!(cfg.auth, AuthMethod::OAuth),
            "auth overridden to oauth"
        );
        assert_eq!(cfg.default_model, "claude-opus-4-7");
    }

    #[test]
    fn register_with_env_auth_override() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(r#"rb.providers.register("zai", { auth = rb.auth.env("MY_KEY") })"#)
            .exec()
            .expect("register zai with env override");
        let cfg = registry.lock().unwrap().get("zai").unwrap().clone();
        assert_eq!(cfg.api_key_env(), Some("MY_KEY"));
    }

    use rb_providers::credential::{
        Credential, CredentialContext, CredentialSource, FileOAuthStore, Secret, credential_source,
    };

    /// The source `cfg`'s auth gives it, as a driver would build it.
    fn source_for(cfg: &ProviderConfig) -> Arc<dyn CredentialSource> {
        let ctx = CredentialContext {
            oauth_store: Arc::new(FileOAuthStore(rb_providers::auth::AuthPaths {
                secrets_path: "/nonexistent/secrets.json".into(),
                login_lock_path: "/nonexistent/secrets.login.lock".into(),
            })),
            env_defaults: vec![],
        };
        credential_source(cfg, &ctx, &rb_providers::HttpOptions::default())
    }

    fn api_key(key: &str) -> Credential {
        Credential::ApiKey(Secret::new(key))
    }

    #[test]
    fn a_function_key_is_not_called_at_registration_and_never_printed() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            calls = 0
            rb.providers.register("zai", {
              auth = function() calls = calls + 1; return "s3cr3t-key" end,
            })
        "#,
        )
        .exec()
        .expect("register zai with function auth");

        let calls: i64 = lua.globals().get("calls").unwrap();
        assert_eq!(calls, 0, "registering must not run the function");

        let cfg = registry.lock().unwrap().get("zai").unwrap().clone();
        assert!(cfg.registered);
        assert!(matches!(&cfg.auth, AuthMethod::Function { call: Some(_) }));
        // A function key is not an env var.
        assert!(cfg.api_key_env().is_none());
        let dbg = format!("{cfg:?}");
        assert!(
            dbg.contains("<function>") && !dbg.contains("s3cr3t-key"),
            "Debug shows that a function is there and nothing it returned: {dbg}"
        );
    }

    #[tokio::test]
    async fn a_function_key_runs_on_demand_and_again_after_a_rejection() {
        let (lua, registry) = vm_with_builtin_providers();
        // The marker and the bare function are the same thing.
        lua.load(
            r#"
            calls = 0
            rb.providers.register("zai", {
              auth = rb.auth.fn(function() calls = calls + 1; return "key-" .. calls .. "\n" end),
            })
        "#,
        )
        .exec()
        .expect("register zai with rb.auth.fn");
        let cfg = registry.lock().unwrap().get("zai").unwrap().clone();
        let source = source_for(&cfg);
        let calls = || lua.globals().get::<i64>("calls").unwrap();

        assert_eq!(calls(), 0);
        assert_eq!(source.credential().await.unwrap(), api_key("key-1"));
        assert_eq!(source.credential().await.unwrap(), api_key("key-1"));
        assert_eq!(calls(), 1, "the key is kept until the endpoint rejects it");

        // The endpoint answered 401 for key-1: the function runs again and
        // its new key is the one sent.
        assert!(source.refresh(&api_key("key-1")).await.unwrap());
        assert_eq!(calls(), 2);
        assert_eq!(source.credential().await.unwrap(), api_key("key-2"));

        // A late 401 for the old key finds the new one and runs nothing.
        assert!(source.refresh(&api_key("key-1")).await.unwrap());
        assert_eq!(calls(), 2);
    }

    #[tokio::test]
    async fn a_function_key_that_fails_says_why_without_breaking_the_vm() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            rb.providers.register("zai", {
              auth = function() error("vault is locked") end,
            })
            rb.providers.register("zai-coding", { auth = function() return 42 end })
        "#,
        )
        .exec()
        .expect("registering never runs the functions");

        let failing = registry.lock().unwrap().get("zai").unwrap().clone();
        let error = source_for(&failing).credential().await.unwrap_err();
        assert!(
            error.message.contains("vault is locked") && !error.message.contains("traceback"),
            "{error}"
        );

        let wrong = registry.lock().unwrap().get("zai-coding").unwrap().clone();
        let error = source_for(&wrong).credential().await.unwrap_err();
        assert!(error.message.contains("as a string"), "{error}");
    }

    #[test]
    fn a_function_key_runs_under_a_time_budget() {
        let (lua, _registry) = vm_with_builtin_providers();
        // The shipped budget is 10 s. A short one shows the same cut-off.
        let function: mlua::Function = lua
            .load("return function() while true do end end")
            .eval()
            .unwrap();
        let error =
            call_key_function(&lua.weak(), &function, Duration::from_millis(100)).unwrap_err();
        assert!(error.contains("time budget"), "{error}");
        // The VM works afterwards: the debug hook came off.
        let fine: i64 = lua.load("return 1 + 1").eval().unwrap();
        assert_eq!(fine, 2);
    }

    #[tokio::test]
    async fn a_function_key_of_a_closed_vm_fails_instead_of_panicking() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(r#"rb.providers.register("zai", { auth = function() return "k" end })"#)
            .exec()
            .unwrap();
        let cfg = registry.lock().unwrap().get("zai").unwrap().clone();
        let source = source_for(&cfg);
        assert_eq!(source.credential().await.unwrap(), api_key("k"));

        // The registry the VM filled outlives it, and holds the function. The
        // function must not keep the VM alive, nor crash once it is gone.
        drop(lua);
        let again = source_for(&cfg);
        let error = again.credential().await.unwrap_err();
        assert!(error.message.contains("is gone"), "{error}");
    }

    #[test]
    fn register_unknown_provider_errors() {
        let (lua, _registry) = vm_with_builtin_providers();
        let err = lua
            .load(r#"rb.providers.register("nope")"#)
            .exec()
            .expect_err("registering a non-catalog name must error");
        let msg = err.to_string();
        assert!(msg.contains("nope"), "error names the provider: {msg}");
        assert!(
            msg.contains("rb.providers.add"),
            "error points at the full-declaration path: {msg}"
        );
    }

    #[test]
    fn add_and_setup_count_as_registered() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"
            rb.providers.add({
              name = "mine",
              kind = "openai-compat",
              base_url = "https://example.test/v1",
              auth = rb.auth.env("MINE_API_KEY"),
              default_model = "m-1",
            })
            rb.providers.setup({
              custom = { kind = "openai-compat", base_url = "https://c.test/v1",
                         api_key_env = "C_KEY", default_model = "c-1" },
            })
        "#,
        )
        .exec()
        .expect("add + setup");

        let locked = registry.lock().unwrap();
        assert!(locked.get("mine").unwrap().registered, "add() registers");
        assert!(
            locked.get("custom").unwrap().registered,
            "setup() registers"
        );
        // Back-compat: api_key_env string maps to Env auth.
        assert_eq!(locked.get("custom").unwrap().api_key_env(), Some("C_KEY"));
    }

    #[test]
    fn registry_filter_round_trips_through_get() {
        let (lua, _registry) = vm_with_builtin_providers();
        let got: Table = lua
            .load(r#"return rb.providers.get("openai-chatgpt")"#)
            .eval()
            .expect("rb.providers.get openai-chatgpt");
        let filter: Table = got.get("registry_filter").expect("registry_filter table");
        let suffixes: Vec<String> = filter
            .get::<Table>("suffixes")
            .unwrap()
            .sequence_values::<String>()
            .collect::<mlua::Result<_>>()
            .unwrap();
        assert!(suffixes.contains(&"-sol".to_string()));
        let substrings: Vec<String> = filter
            .get::<Table>("substrings")
            .unwrap()
            .sequence_values::<String>()
            .collect::<mlua::Result<_>>()
            .unwrap();
        assert!(substrings.contains(&"-codex-".to_string()));
    }

    #[test]
    fn register_can_override_billing_and_rejects_unknown_values() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(r#"rb.providers.register("zai-coding", { billing = "per-token" })"#)
            .exec()
            .expect("register with billing");
        let got = registry.lock().unwrap().get("zai-coding").cloned().unwrap();
        assert_eq!(got.billing, ProviderBilling::PerToken);

        let err = lua
            .load(r#"rb.providers.register("zai", { billing = "free" })"#)
            .exec()
            .expect_err("unknown billing is an error");
        assert!(err.to_string().contains("billing"), "{err}");

        let table: Table = lua
            .load(r#"return rb.providers.get("zai-coding")"#)
            .eval()
            .unwrap();
        assert_eq!(table.get::<String>("billing").unwrap(), "per-token");
    }

    #[test]
    fn auth_command_declares_a_helper_key_with_a_cache_time() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"rb.providers.register("zai", {
                 auth = rb.auth.command{ argv = { "pass", "show", "zai" }, cache_secs = 60 },
               })
               rb.providers.add{
                 name = "gw", kind = "openai-compat", base_url = "http://gw/v1",
                 default_model = "m",
                 auth = rb.auth.command{ argv = { "vault-key" } },
               }"#,
        )
        .exec()
        .expect("declare helper auth");

        let registry = registry.lock().unwrap();
        let zai = registry.get("zai").unwrap();
        assert!(matches!(
            &zai.auth,
            AuthMethod::Command { argv, cache_secs }
                if argv == &["pass", "show", "zai"] && *cache_secs == 60
        ));
        let gw = registry.get("gw").unwrap();
        assert!(matches!(
            &gw.auth,
            AuthMethod::Command { cache_secs, .. } if *cache_secs == DEFAULT_COMMAND_CACHE_SECS
        ));

        let table = provider_to_table(&lua, gw).unwrap();
        let auth: Table = table.get("auth").unwrap();
        assert_eq!(auth.get::<String>("__rb_auth").unwrap(), "command");
    }

    #[test]
    fn auth_command_needs_a_program() {
        let (lua, _) = vm_with_builtin_providers();
        for call in ["rb.auth.command{}", "rb.auth.command{ argv = {} }"] {
            assert!(lua.load(call).exec().is_err(), "{call} must be refused");
        }
    }

    #[test]
    fn a_provider_takes_headers_a_token_endpoint_and_a_kind_of_its_own() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"rb.providers.add{
                 name = "mine", kind = "my-vendor", default_model = "m",
                 base_url = "https://gw.example/v1",
                 auth_base_url = "https://login.example",
                 headers = { ["x-tenant"] = "acme" },
               }
               rb.providers.register("anthropic", { headers = { ["x-route"] = "eu" } })"#,
        )
        .exec()
        .expect("declare");
        let registry = registry.lock().unwrap();
        let mine = registry.get("mine").unwrap();
        assert_eq!(mine.kind.as_str(), "my-vendor");
        assert_eq!(mine.auth_base_url.as_deref(), Some("https://login.example"));
        assert_eq!(
            mine.headers.get("x-tenant").map(String::as_str),
            Some("acme")
        );
        let anthropic = registry.get("anthropic").unwrap();
        assert_eq!(
            anthropic.headers.get("x-route").map(String::as_str),
            Some("eu")
        );

        // A kind that is not a plain key is refused where it is written.
        let (lua, _) = vm_with_builtin_providers();
        let error = lua
            .load(r#"rb.providers.add{ name = "x", kind = "My Vendor", default_model = "m" }"#)
            .exec()
            .expect_err("a kind with a space");
        assert!(
            error.to_string().contains("invalid provider kind"),
            "{error}"
        );
    }
    #[test]
    fn a_provider_takes_a_client_certificate_and_a_ca() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"rb.providers.register("anthropic", {
                 base_url = "https://llm.corp.example",
                 tls = { client_cert = "~/certs/me.pem", client_key = "~/certs/me.key",
                         ca_cert = "/etc/corp/ca.pem" },
               })
               rb.providers.add{ name = "mine", kind = "openai-compat", default_model = "m",
                 base_url = "https://gw.example/v1", tls = { client_cert = "/c.pem" } }
               local tls = rb.providers.get("anthropic").tls
               assert(tls.client_cert == "~/certs/me.pem" and tls.ca_cert == "/etc/corp/ca.pem")"#,
        )
        .exec()
        .expect("declare");
        let registry = registry.lock().unwrap();
        let anthropic = &registry.get("anthropic").unwrap().tls;
        assert_eq!(anthropic.client_key.as_deref(), Some("~/certs/me.key"));
        assert_eq!(
            registry.get("mine").unwrap().tls.client_cert.as_deref(),
            Some("/c.pem")
        );

        // A typo is refused, so a certificate is never dropped quietly.
        let (lua, _) = vm_with_builtin_providers();
        let error = lua
            .load(r#"rb.providers.register("anthropic", { tls = { client_crt = "/c.pem" } })"#)
            .exec()
            .expect_err("unknown tls key");
        assert!(
            error.to_string().contains("tls.client_crt: unknown key"),
            "{error}"
        );
    }

    #[test]
    fn an_entry_keeps_the_options_its_kind_reads() {
        let (lua, registry) = vm_with_builtin_providers();
        lua.load(
            r#"rb.providers.setup({ flaky = { kind = "fake", default_model = "fake",
                 options = { schedule = { 429, "ok" }, cycle = true } } })
               rb.providers.register("flaky", { options = { schedule = { "reset" } } })
               assert(rb.providers.get("flaky").options.schedule[1] == "reset")"#,
        )
        .exec()
        .expect("declare");
        let registry = registry.lock().unwrap();
        assert_eq!(
            registry.get("flaky").unwrap().options,
            serde_json::json!({ "schedule": ["reset"] })
        );

        let (lua, _) = vm_with_builtin_providers();
        let error = lua
            .load(r#"rb.providers.add{ name = "x", kind = "fake", default_model = "m", options = 3 }"#)
            .exec()
            .expect_err("options that are no table");
        assert!(
            error.to_string().contains("`options` must be a table"),
            "{error}"
        );
    }
}
