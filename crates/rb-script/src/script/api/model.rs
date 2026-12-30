//! `rb.model` (`lua-api.md` 14): one request to a model, for plugins that
//! declared `model`.
//!
//! No tools and no history of the session: the text a plugin gives is all the
//! model sees. The usage is the callback session's, booked under the
//! plugin's name, so a plugin cannot spend what the user does not see.

use super::access::check_switch;
use super::authority::Caller;
use super::host::{Bridge, CompleteRequest, Completed, ModelChoice};
use super::{callback_session, fail, options};
use mlua::{IntoLua, Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::model::ReasoningEffort;
use rb_schema::transcript::Role;
use rb_schema::usage::Usage;
use std::sync::Arc;
use std::time::Duration;

const WHAT: &str = "rb.model.complete";
const DEFAULT_MAX_TOKENS: u32 = 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// The `Usage` shape of `lua-api.md` 21.2.
pub fn usage_table(lua: &Lua, usage: &Usage, cost: Option<f64>) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("input_tokens", usage.input_tokens)?;
    table.set("output_tokens", usage.output_tokens)?;
    table.set("cache_read_tokens", usage.cache_read_tokens)?;
    table.set("cache_write_tokens", usage.cache_creation_tokens)?;
    table.set("total_tokens", usage.total_tokens())?;
    table.set("context_tokens", usage.context_tokens())?;
    table.set("cost_usd", cost)?;
    Ok(table)
}

impl IntoLua for Completed {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        let table = lua.create_table()?;
        table.set("text", self.text)?;
        table.set("usage", usage_table(lua, &self.usage, self.cost_usd)?)?;
        table.set("provider", self.provider)?;
        table.set("model", self.model)?;
        Ok(Value::Table(table))
    }
}

fn parse(table: Table) -> mlua::Result<CompleteRequest> {
    let mut prompt: Option<String> = None;
    let mut messages: Option<Vec<(Role, String)>> = None;
    let mut system = None;
    let mut model = ModelChoice::Small;
    let mut max_tokens = DEFAULT_MAX_TOKENS;
    let mut reasoning = None;
    let mut timeout = DEFAULT_TIMEOUT;
    let known = [
        "prompt",
        "messages",
        "system",
        "model",
        "max_tokens",
        "reasoning",
        "timeout_ms",
    ];
    for (key, value) in options(WHAT, Some(table), &known)? {
        let text = |value: &Value| match value {
            Value::String(text) => Ok(text.to_str()?.to_string()),
            _ => Err(fail(WHAT, format!("{key} must be a string"))),
        };
        match key.as_str() {
            "prompt" => prompt = Some(text(&value)?),
            "system" => system = Some(text(&value)?),
            "model" => {
                model = match text(&value)?.as_str() {
                    "small" => ModelChoice::Small,
                    "session" => ModelChoice::Session,
                    named
                        if named
                            .split_once('/')
                            .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty()) =>
                    {
                        ModelChoice::Named(named.to_string())
                    }
                    other => {
                        return Err(fail(
                            WHAT,
                            format!(
                                "model is {other:?}, expected small, session or <provider>/<model>"
                            ),
                        ));
                    }
                }
            }
            "max_tokens" => match value {
                Value::Integer(n) if (1..=1_000_000).contains(&n) => max_tokens = n as u32,
                _ => {
                    return Err(fail(
                        WHAT,
                        "max_tokens must be an integer from 1 to 1000000",
                    ));
                }
            },
            "reasoning" => {
                reasoning = Some(match text(&value)?.as_str() {
                    "off" => ReasoningEffort::Off,
                    "low" => ReasoningEffort::Low,
                    "medium" => ReasoningEffort::Medium,
                    "high" => ReasoningEffort::High,
                    other => {
                        return Err(fail(
                            WHAT,
                            format!("reasoning is {other:?}, expected off, low, medium or high"),
                        ));
                    }
                })
            }
            "timeout_ms" => match value {
                Value::Integer(n) if n >= 1 => timeout = Duration::from_millis(n as u64),
                _ => return Err(fail(WHAT, "timeout_ms must be a positive integer")),
            },
            _ => {
                let Value::Table(list) = &value else {
                    return Err(fail(WHAT, "messages must be a list of { role, text }"));
                };
                let mut rows = Vec::new();
                for item in list.sequence_values::<Value>() {
                    let Value::Table(row) = item? else {
                        return Err(fail(WHAT, "messages must be a list of { role, text }"));
                    };
                    for (key, _) in options(WHAT, Some(row.clone()), &["role", "text"])? {
                        let _ = key;
                    }
                    let role = match row.get::<Option<String>>("role")?.as_deref() {
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        _ => {
                            return Err(fail(WHAT, "a message's role is user or assistant"));
                        }
                    };
                    let text = row
                        .get::<Option<String>>("text")?
                        .ok_or_else(|| fail(WHAT, "a message needs text"))?;
                    rows.push((role, text));
                }
                messages = Some(rows);
            }
        }
    }
    let messages = match (prompt, messages) {
        (Some(_), Some(_)) => return Err(fail(WHAT, "give prompt or messages, not both")),
        (Some(prompt), None) => vec![(Role::User, prompt)],
        (None, Some(messages)) => messages,
        (None, None) => return Err(fail(WHAT, "give prompt or messages")),
    };
    if messages.is_empty() || !matches!(messages.last(), Some((Role::User, _))) {
        return Err(fail(WHAT, "the last message must be the user's"));
    }
    if messages.iter().all(|(_, text)| text.trim().is_empty()) {
        return Err(fail(WHAT, "there is no text to send"));
    }
    Ok(CompleteRequest {
        messages,
        system,
        model,
        max_tokens,
        reasoning,
        timeout,
    })
}

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "model")?;
    let complete = rb_lua::actor::waiting_function(lua, WHAT, move |lua, spec: Table| {
        let caller = Caller::now(lua);
        check_switch(lua, &caller, WHAT, "model")?;
        let session = callback_session(lua, WHAT)?;
        let request = parse(spec)?;
        let host = bridge.get(WHAT)?;
        let owner = match caller.key().as_str() {
            "host" => "user".to_string(),
            other => other.to_string(),
        };
        let run = host.complete(&session, &owner, request);
        Ok(run)
    })?;
    ns.set("complete", complete)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            WHAT,
            "fun(spec: { prompt: string?, messages: { role: string, text: string }[]?, system: string?, model: string?, max_tokens: integer?, reasoning: string?, timeout_ms: integer? }): { text: string, usage: table, provider: string, model: string }",
            "One request to a model: no tools, and nothing of the session's conversation. Give `prompt` or `messages` (the last one the user's). `model` is `small` (default: the `small` tier alias, else the session's), `session`, or `<provider>/<model>`. `reasoning` is `off` (default unless the tier sets it), `low`, `medium` or `high`. The usage is added to the callback session's total and attributed to the plugin. Needs the `model` capability.",
        )
        .capability("model")
        .phase(Phase::Run)
        .is_async()
        .vms(&[VmKind::Session]),
    )
}
