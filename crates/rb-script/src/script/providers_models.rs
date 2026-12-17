//! The `models` option of `rb.providers.register` / `add` / `setup`: a list
//! of names, a map of per-model metadata, or a function over the merged list.
//!
//! The map and the function state what the catalog's last layer holds (see
//! [`rb_providers::models::overrides`]). A function is not called here: it
//! becomes a [`ModelsFunction`] the catalog calls whenever it rebuilds a
//! provider's list, because the list the endpoint serves arrives after
//! `init.lua` has loaded.

use anyhow::{Result, anyhow, bail};
use mlua::{Lua, Table, Value};
use rb_providers::config::ProviderConfig;
use rb_providers::models::overrides::{
    ModelEntry, ModelOverride, ModelsFunction, PriceOverride, Thinking,
};
use rb_providers::{ReasoningEffort, TransportLimits};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// How long a models function may run per call. The per-handler budget.
const MODELS_FUNCTION_BUDGET: Duration = Duration::from_millis(super::HOOK_BUDGET_MS);

const FIELDS: &[&str] = &[
    "context_window",
    "max_output_tokens",
    "efforts",
    "effort_names",
    "default_effort",
    "thinking",
    "modalities",
    "pricing",
    "transport",
];

/// What a `models` option holds.
pub(super) enum ModelsOption {
    Names(Vec<String>),
    Map(BTreeMap<String, ModelOverride>),
    Function(mlua::Function),
}

/// Read the `models` option of `spec`, if it has one.
pub(super) fn models_option(spec: &Table, notes: &mut Vec<String>) -> Result<Option<ModelsOption>> {
    match spec.get::<Value>("models").map_err(|e| anyhow!("{e}"))? {
        Value::Nil => Ok(None),
        Value::Function(function) => Ok(Some(ModelsOption::Function(function))),
        Value::Table(table) => {
            if table.raw_len() > 0 {
                let mut names = Vec::new();
                for value in table.sequence_values::<Value>() {
                    match value.map_err(|e| anyhow!("{e}"))? {
                        Value::String(name) => names.push(name.to_str()?.to_string()),
                        other => bail!(
                            "`models` mixes names with other values ({}): use a list of names \
                             or a map of model id to metadata",
                            other.type_name()
                        ),
                    }
                }
                if table.pairs::<Value, Value>().count() != names.len() {
                    bail!("`models` mixes a list of names with a map: use one or the other");
                }
                return Ok(Some(ModelsOption::Names(names)));
            }
            let mut map = BTreeMap::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair.map_err(|e| anyhow!("{e}"))?;
                let Value::String(id) = key else {
                    bail!(
                        "`models` keys must be model ids (strings), got {}",
                        key.type_name()
                    );
                };
                let id = id.to_str()?.to_string();
                let Value::Table(fields) = value else {
                    bail!(
                        "models[{id:?}] must be a table of metadata, got {}",
                        value.type_name()
                    );
                };
                let parsed = parse_override(&format!("models[{id:?}]"), &fields, false, notes)?;
                map.insert(id, parsed);
            }
            if map.is_empty() {
                return Ok(Some(ModelsOption::Names(Vec::new())));
            }
            Ok(Some(ModelsOption::Map(map)))
        }
        other => bail!(
            "`models` must be a list of names, a map of model id to metadata, or a function, \
             got {}",
            other.type_name()
        ),
    }
}

/// Put a `models` option on `cfg`. A list of names is the menu hint it
/// always was. A map leaves the hint alone: the catalog adds the map's models
/// to the menu once it has adopted the registry's list, so one entry cannot
/// hide the rest.
pub(super) fn apply(lua: &Lua, cfg: &mut ProviderConfig, option: ModelsOption) {
    match option {
        ModelsOption::Names(names) => cfg.models = names,
        ModelsOption::Map(map) => cfg.model_overrides.models = map,
        ModelsOption::Function(function) => {
            cfg.model_overrides.function = Some(models_function(lua, function));
        }
    }
}

fn models_function(lua: &Lua, function: mlua::Function) -> ModelsFunction {
    // Held weakly, like a key function: a registry that lives in the VM must
    // not keep the VM alive through a cycle.
    let lua = lua.weak();
    ModelsFunction::new(move |list| {
        let lua = lua
            .try_upgrade()
            .ok_or("the Lua state that holds the models function is gone")?;
        rb_lua::deadline::with_budget(
            &lua,
            MODELS_FUNCTION_BUDGET,
            "the models function ran past its time budget",
            || call(&lua, &function, &list),
        )
        .map_err(|error| {
            // A Lua error carries a traceback; the first line says what happened.
            let text = error.to_string();
            text.lines().next().unwrap_or_default().to_string()
        })
    })
}

fn call(
    lua: &Lua,
    function: &mlua::Function,
    list: &[ModelEntry],
) -> mlua::Result<Vec<ModelEntry>> {
    let items = lua.create_table()?;
    for (index, entry) in list.iter().enumerate() {
        items.set(index + 1, entry_to_table(lua, entry)?)?;
    }
    let returned: Value = function.call(items.clone())?;
    // The function may edit in place and return nothing.
    let table = match returned {
        Value::Nil => items,
        Value::Table(table) => table,
        other => {
            return Err(mlua::Error::runtime(format!(
                "the models function must return the list, got {}",
                other.type_name()
            )));
        }
    };
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for (index, item) in table.sequence_values::<Value>().enumerate() {
        let Value::Table(item) = item? else {
            return Err(mlua::Error::runtime(format!(
                "models list item {} is not a table",
                index + 1
            )));
        };
        out.push(
            entry_from_table(index + 1, &item, &mut notes)
                .map_err(|e| mlua::Error::runtime(e.to_string()))?,
        );
    }
    // The items carry no source line: the report points at the function.
    report_at(lua, &definition_of(function), notes);
    Ok(out)
}

fn entry_to_table(lua: &Lua, entry: &ModelEntry) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("id", entry.id.as_str())?;
    let f = &entry.fields;
    if let Some(v) = f.context_window {
        t.set("context_window", v)?;
    }
    if let Some(v) = f.max_output_tokens {
        t.set("max_output_tokens", v)?;
    }
    if let Some(levels) = &f.efforts {
        t.set(
            "efforts",
            levels.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        )?;
    }
    if let Some(names) = &f.effort_names {
        let entries = lua.create_table()?;
        for (level, name) in names {
            entries.set(level.as_str(), name.as_str())?;
        }
        t.set("effort_names", entries)?;
    }
    if let Some(v) = f.default_effort {
        t.set("default_effort", v.as_str())?;
    }
    if let Some(v) = f.thinking {
        t.set("thinking", v.as_str())?;
    }
    if let Some(input) = &f.input_modalities {
        let m = lua.create_table()?;
        m.set("input", input.clone())?;
        t.set("modalities", m)?;
    }
    if let Some(price) = &f.pricing {
        let p = lua.create_table()?;
        for (key, value) in [
            ("input", price.input),
            ("output", price.output),
            ("cache_read", price.cache_read),
            ("cache_write", price.cache_write),
        ] {
            if let Some(value) = value {
                p.set(key, value)?;
            }
        }
        t.set("pricing", p)?;
    }
    if !f.transport.is_empty() {
        t.set("transport", transport_table(lua, &f.transport)?)?;
    }
    Ok(t)
}

fn entry_from_table(position: usize, table: &Table, notes: &mut Vec<String>) -> Result<ModelEntry> {
    let id = match table.get::<Value>("id").map_err(|e| anyhow!("{e}"))? {
        Value::String(id) if !id.as_bytes().is_empty() => id.to_str()?.to_string(),
        _ => bail!("models list item {position} needs a string `id`"),
    };
    let fields = parse_override(&format!("models list item {id:?}"), table, true, notes)?;
    Ok(ModelEntry { id, fields })
}

/// Read the metadata fields of one model. An unknown field is an error that
/// names it.
///
/// A bad `transport` field is not worth failing the whole file for: it is
/// dropped and its message pushed to `notes`, for the loader to report at the
/// line that wrote it.
fn parse_override(
    at: &str,
    table: &Table,
    allow_id: bool,
    notes: &mut Vec<String>,
) -> Result<ModelOverride> {
    let mut out = ModelOverride::default();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| anyhow!("{e}"))?;
        let Value::String(key) = key else {
            bail!("{at}: field names must be strings, got {}", key.type_name());
        };
        let key = key.to_str()?.to_string();
        match key.as_str() {
            "id" if allow_id => {}
            "context_window" => out.context_window = Some(count(at, &key, &value)?),
            "max_output_tokens" => out.max_output_tokens = Some(count(at, &key, &value)?),
            "efforts" => out.efforts = Some(efforts(at, &value)?),
            "effort_names" => out.effort_names = Some(effort_names(at, &value)?),
            "default_effort" => {
                let name = string(at, &key, &value)?;
                out.default_effort = Some(effort(at, &key, &name)?);
            }
            "thinking" => {
                let name = string(at, &key, &value)?;
                out.thinking = Some(Thinking::parse(&name).ok_or_else(|| {
                    anyhow!(
                        "{at}: `thinking` must be \"always\", \"optional\" or \"never\", got {name:?}"
                    )
                })?);
            }
            "modalities" => out.input_modalities = Some(modalities(at, &value)?),
            "pricing" => out.pricing = Some(pricing(at, &value)?),
            "transport" => {
                if let Some(limits) = transport(&format!("{at}.transport"), &value, notes) {
                    out.transport = limits;
                }
            }
            other => bail!(
                "{at}: unknown field {other:?} (known fields: {})",
                FIELDS.join(", ")
            ),
        }
    }
    if let (Some(default), Some(list)) = (out.default_effort, &out.efforts)
        && !list.contains(&default)
    {
        bail!(
            "{at}: `default_effort` {:?} is not one of its `efforts`",
            default.as_str()
        );
    }
    Ok(out)
}

/// Read a `transport` table: the retry and idle-timeout limits of a model
/// or a provider. Zero is valid for both (no retries, no idle timeout).
///
/// Each field stands alone: a bad one is pushed to `notes` and dropped, and
/// the valid ones are kept. `None` means the value is not a table at all.
pub(super) fn transport(
    at: &str,
    value: &Value,
    notes: &mut Vec<String>,
) -> Option<TransportLimits> {
    let Value::Table(table) = value else {
        notes.push(format!("{at} must be a table, got {}", value.type_name()));
        return None;
    };
    let mut out = TransportLimits::default();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = match pair {
            Ok(pair) => pair,
            Err(error) => {
                notes.push(format!("{at}: {error}"));
                continue;
            }
        };
        let Value::String(key) = key else {
            notes.push(format!(
                "{at}: field names must be strings, got {}",
                key.type_name()
            ));
            continue;
        };
        let key = key.to_string_lossy();
        if !TransportLimits::FIELDS.contains(&key.as_str()) {
            notes.push(format!(
                "{at}: unknown field {key:?} (known fields: {})",
                TransportLimits::FIELDS.join(", ")
            ));
            continue;
        }
        let n = match &value {
            Value::Integer(i) => Some(*i),
            Value::Number(f) if f.fract() == 0.0 && f.is_finite() => Some(*f as i64),
            _ => None,
        };
        let Some(n) = n.filter(|n| *n >= 0) else {
            notes.push(format!(
                "{at}: `{key}` must be a non-negative integer, got {}",
                match &value {
                    Value::Integer(i) => i.to_string(),
                    Value::Number(f) => f.to_string(),
                    other => other.type_name().to_string(),
                }
            ));
            continue;
        };
        match key.as_str() {
            "max_retries" => match u32::try_from(n) {
                Ok(n) => out.max_retries = Some(n),
                Err(_) => notes.push(format!("{at}: `max_retries` must be below 2^32, got {n}")),
            },
            "max_retry_delay_secs" => out.max_retry_delay_secs = Some(n as u64),
            "stream_idle_timeout_secs" => out.stream_idle_timeout_secs = Some(n as u64),
            _ => unreachable!("checked against TransportLimits::FIELDS"),
        }
    }
    Some(out)
}

/// The Lua table of `limits`, with only the fields it states.
pub(super) fn transport_table(lua: &Lua, limits: &TransportLimits) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    if let Some(v) = limits.max_retries {
        t.set("max_retries", v)?;
    }
    if let Some(v) = limits.max_retry_delay_secs {
        t.set("max_retry_delay_secs", v)?;
    }
    if let Some(v) = limits.stream_idle_timeout_secs {
        t.set("stream_idle_timeout_secs", v)?;
    }
    Ok(t)
}

fn count(at: &str, key: &str, value: &Value) -> Result<u32> {
    let n = match value {
        Value::Integer(i) => *i,
        Value::Number(f) if f.fract() == 0.0 && f.is_finite() => *f as i64,
        _ => bail!(
            "{at}: `{key}` must be a positive integer, got {}",
            value.type_name()
        ),
    };
    u32::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow!("{at}: `{key}` must be a positive integer below 2^32, got {n}"))
}

fn string(at: &str, key: &str, value: &Value) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.to_str()?.to_string()),
        other => bail!("{at}: `{key}` must be a string, got {}", other.type_name()),
    }
}

fn effort(at: &str, key: &str, name: &str) -> Result<ReasoningEffort> {
    ReasoningEffort::parse(name).ok_or_else(|| {
        anyhow!("{at}: `{key}` names no level: {name:?} (off, low, medium, high, xhigh, max)")
    })
}

fn strings(at: &str, key: &str, value: &Value) -> Result<Vec<String>> {
    let Value::Table(list) = value else {
        bail!(
            "{at}: `{key}` must be a list of strings, got {}",
            value.type_name()
        );
    };
    let mut out = Vec::new();
    for item in list.sequence_values::<Value>() {
        out.push(string(at, key, &item.map_err(|e| anyhow!("{e}"))?)?);
    }
    if list.pairs::<Value, Value>().count() != out.len() {
        bail!("{at}: `{key}` must be a list of strings");
    }
    Ok(out)
}

fn effort_names(at: &str, value: &Value) -> Result<HashMap<ReasoningEffort, String>> {
    let Value::Table(table) = value else {
        bail!("{at}: `effort_names` must map levels to strings");
    };
    let mut names = HashMap::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| anyhow!("{e}"))?;
        let key = string(at, "effort_names", &key)?;
        let level = effort(at, "effort_names", &key)?;
        let name = string(at, &format!("effort_names.{key}"), &value)?;
        if name.trim().is_empty() {
            bail!("{at}: `effort_names.{key}` must not be blank");
        }
        if names.insert(level, name).is_some() {
            bail!("{at}: `effort_names` repeats {level}");
        }
    }
    Ok(names)
}

fn efforts(at: &str, value: &Value) -> Result<Vec<ReasoningEffort>> {
    let names = strings(at, "efforts", value)?;
    if names.is_empty() {
        bail!("{at}: `efforts` must name at least one level");
    }
    let mut out: Vec<ReasoningEffort> = Vec::new();
    for name in names {
        let level = effort(at, "efforts", &name)?;
        if !out.contains(&level) {
            out.push(level);
        }
    }
    Ok(out)
}

fn modalities(at: &str, value: &Value) -> Result<Vec<String>> {
    let Value::Table(table) = value else {
        bail!(
            "{at}: `modalities` must be a table, got {}",
            value.type_name()
        );
    };
    let mut input = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| anyhow!("{e}"))?;
        match &key {
            Value::String(k) if k.as_bytes() == b"input" => {
                input = Some(strings(at, "modalities.input", &value)?);
            }
            Value::String(k) => bail!(
                "{at}: unknown field \"modalities.{}\" (known: input)",
                k.to_str()?
            ),
            other => bail!(
                "{at}: `modalities` keys must be strings, got {}",
                other.type_name()
            ),
        }
    }
    input.ok_or_else(|| anyhow!("{at}: `modalities` needs `input`"))
}

fn pricing(at: &str, value: &Value) -> Result<PriceOverride> {
    let Value::Table(table) = value else {
        bail!("{at}: `pricing` must be a table, got {}", value.type_name());
    };
    let mut out = PriceOverride::default();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair.map_err(|e| anyhow!("{e}"))?;
        let Value::String(key) = key else {
            bail!(
                "{at}: `pricing` keys must be strings, got {}",
                key.type_name()
            );
        };
        let key = key.to_str()?.to_string();
        let price = match &value {
            Value::Integer(i) => *i as f64,
            Value::Number(f) => *f,
            other => bail!(
                "{at}: `pricing.{key}` must be a number (USD per million tokens), got {}",
                other.type_name()
            ),
        };
        if !price.is_finite() || price < 0.0 {
            bail!("{at}: `pricing.{key}` must not be negative");
        }
        match key.as_str() {
            "input" => out.input = Some(price),
            "output" => out.output = Some(price),
            "cache_read" => out.cache_read = Some(price),
            "cache_write" => out.cache_write = Some(price),
            other => bail!(
                "{at}: unknown field \"pricing.{other}\" (known: input, output, cache_read, cache_write)"
            ),
        }
    }
    Ok(out)
}

/// Problems found while reading `init.lua` that do not stop it, each with the
/// `file:line` of the call that carried them. The loader drains them into its
/// config errors.
#[derive(Default)]
struct Notes(Vec<(String, String)>);

/// Record `messages` against the Lua call running now.
pub(super) fn report(lua: &Lua, messages: Vec<String>) {
    if messages.is_empty() {
        return;
    }
    let at = rb_lua::attribution::caller_location(lua).unwrap_or_default();
    report_at(lua, &at, messages);
}

/// Record `messages` against `at`. A message already recorded for `at` is not
/// recorded again: the models function runs on every catalog rebuild.
fn report_at(lua: &Lua, at: &str, messages: Vec<String>) {
    if messages.is_empty() {
        return;
    }
    let mut notes = lua.remove_app_data::<Notes>().unwrap_or_default();
    for message in messages {
        let note = (at.to_string(), message);
        if !notes.0.contains(&note) {
            notes.0.push(note);
        }
    }
    lua.set_app_data(notes);
}

/// `file:line` where `function` is defined.
fn definition_of(function: &mlua::Function) -> String {
    let info = function.info();
    let file = info
        .source
        .as_deref()
        .map(|s| s.trim_start_matches('@').to_string())
        .or(info.short_src)
        .unwrap_or_default();
    format!("{file}:{}", info.line_defined.unwrap_or(0))
}

/// The problems recorded since the last call, as (`file:line`, message).
pub(super) fn take_reports(lua: &Lua) -> Vec<(String, String)> {
    lua.remove_app_data::<Notes>().unwrap_or_default().0
}
