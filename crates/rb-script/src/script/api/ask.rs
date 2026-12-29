//! `rb.ask` (`lua-api.md` 15): a question of kind `plugin` for the user of
//! the callback's session (plugins A8).
//!
//! The question goes to the clients of the session at the top of the
//! callback's tree and waits there like any other. With no client attached,
//! in a run with nobody to ask, or after `timeout_ms`, the call returns the
//! default at once. A callback that ends while it waits (its turn was
//! cancelled) takes the question off the clients' screens.

use super::authority::{Caller, plugin_capability};
use mlua::{Lua, Table, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use rb_schema::question::{Answer, FieldKind, QuestionField, QuestionOption};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// A question `rb.ask` raises, for the user of `session_id`'s tree.
#[derive(Clone, Debug)]
pub struct PluginQuestion {
    pub session_id: String,
    pub title: String,
    pub body: String,
    pub options: Vec<QuestionOption>,
    pub fields: Vec<QuestionField>,
    /// The option taken when nobody answers.
    pub default: String,
    /// `plugin:<name>` when a plugin asked.
    pub source: Option<String>,
}

/// Where `rb.ask` sends its questions: the host routes them to the clients
/// of the session at the top of the callback's tree and waits there.
pub trait PluginQuestions: Send + Sync + 'static {
    /// Raise `question`. `Ok` gives its id and the channel its answer comes
    /// on; `Err` gives the choice it was answered with at once, when there
    /// is nobody to ask.
    fn raise(
        &self,
        question: PluginQuestion,
    ) -> Result<(String, oneshot::Receiver<Answer>), String>;

    /// Take question `id` off the clients' screens: its asker stopped
    /// waiting.
    fn withdraw(&self, id: &str);
}

/// Where the VM's questions go. The host sets it once it holds the VM.
#[derive(Clone)]
pub struct QuestionRoute(pub Arc<dyn PluginQuestions>);

/// Withdraws a question when its asker stops waiting without an answer.
struct WithdrawOnDrop {
    questions: Arc<dyn PluginQuestions>,
    id: Option<String>,
}

impl Drop for WithdrawOnDrop {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.questions.withdraw(&id);
        }
    }
}

const WHAT: &str = "rb.ask";

fn fail(reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{WHAT}: {reason}"))
}

/// A question as the spec table gives it, checked.
struct Spec {
    title: String,
    body: String,
    options: Vec<QuestionOption>,
    fields: Vec<QuestionField>,
    default: String,
    timeout: Option<Duration>,
}

fn string(tbl: &Table, key: &str, required: bool) -> mlua::Result<Option<String>> {
    match tbl.get::<Value>(key)? {
        Value::String(text) => Ok(Some(text.to_str()?.to_string())),
        Value::Nil if !required => Ok(None),
        Value::Nil => Err(fail(format!("{key} is required"))),
        other => Err(fail(format!(
            "{key} must be a string, got {}",
            other.type_name()
        ))),
    }
}

fn parse(tbl: &Table) -> mlua::Result<Spec> {
    for pair in tbl.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let known = matches!(&key, Value::String(k)
            if matches!(&*k.to_str()?, "title" | "body" | "options" | "default" | "timeout_ms" | "edit"));
        if !known {
            return Err(fail(format!("unknown key {}", key.to_string()?)));
        }
    }
    let title = string(tbl, "title", true)?.unwrap_or_default();
    let body = string(tbl, "body", false)?.unwrap_or_default();
    let default = string(tbl, "default", true)?.unwrap_or_default();
    let Value::Table(list) = tbl.get::<Value>("options")? else {
        return Err(fail("options must be a list of { id, label }"));
    };
    let mut options: Vec<QuestionOption> = Vec::new();
    for entry in list.sequence_values::<Value>() {
        let Value::Table(option) = entry? else {
            return Err(fail("options must be a list of { id, label }"));
        };
        for pair in option.pairs::<Value, Value>() {
            let (key, _) = pair?;
            if !matches!(&key, Value::String(k) if matches!(&*k.to_str()?, "id" | "label")) {
                return Err(fail(format!("unknown option key {}", key.to_string()?)));
            }
        }
        let id = string(&option, "id", true)?.unwrap_or_default();
        let label = string(&option, "label", false)?.unwrap_or_else(|| id.clone());
        if id.is_empty() || options.iter().any(|o| o.id == id) {
            return Err(fail(format!(
                "option ids must be distinct and not empty: {id:?}"
            )));
        }
        options.push(QuestionOption::new(&id, &label));
    }
    if options.is_empty() {
        return Err(fail("options must name at least one answer"));
    }
    if !options.iter().any(|o| o.id == default) {
        return Err(fail(format!(
            "default {default:?} is not one of the options"
        )));
    }
    let fields = match tbl.get::<Value>("edit")? {
        Value::Nil => Vec::new(),
        Value::Table(edit) => {
            let submit = string(&edit, "submit", true)?.unwrap_or_default();
            let text = string(&edit, "text", true)?.unwrap_or_default();
            let label = string(&edit, "label", false)?;
            let option = options
                .iter_mut()
                .find(|o| o.id == submit && o.id != default)
                .ok_or_else(|| fail("edit.submit must name a non-default option"))?;
            option.submits = true;
            vec![QuestionField {
                name: "text".into(),
                title: label,
                description: None,
                required: true,
                default: Some(text.into()),
                kind: FieldKind::String {
                    format: None,
                    min_length: Some(1),
                    max_length: None,
                },
            }]
        }
        _ => return Err(fail("edit must be a table")),
    };
    let timeout = match tbl.get::<Value>("timeout_ms")? {
        Value::Nil => None,
        Value::Integer(ms) if ms > 0 => Some(Duration::from_millis(ms as u64)),
        _ => return Err(fail("timeout_ms must be a positive integer")),
    };
    Ok(Spec {
        title,
        body,
        options,
        fields,
        default,
        timeout,
    })
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    let ask = rb_lua::actor::waiting_function(lua, WHAT, |lua, tbl: Table| {
        let caller = Caller::now(lua);
        if let Some(plugin) = caller
            .plugins()
            .find(|plugin| !plugin_capability(lua, plugin, "ask"))
        {
            return Err(fail(format!(
                "plugin {plugin} does not declare the ask capability"
            )));
        }
        let spec = parse(&tbl)?;
        let session_id = rb_lua::actor::current_session(lua)
            .ok_or_else(|| fail("no callback is running for a session"))?;
        let questions = lua
            .app_data_ref::<QuestionRoute>()
            .map(|route| route.0.clone())
            .ok_or_else(|| fail("this VM serves no session"))?;
        let default = spec.default.clone();
        let raised = questions.raise(PluginQuestion {
            session_id,
            title: spec.title,
            body: spec.body,
            options: spec.options,
            fields: spec.fields,
            default: spec.default,
            source: caller.plugin().map(|p| format!("plugin:{p}")),
        });
        let timeout = spec.timeout;
        Ok(async move {
            let (id, rx) = match raised {
                Ok(raised) => raised,
                Err(choice) => return Ok(mlua::Variadic::from(vec![choice])),
            };
            let mut guard = WithdrawOnDrop {
                questions,
                id: Some(id),
            };
            let answer = match timeout {
                Some(after) => tokio::time::timeout(after, rx).await.ok(),
                None => Some(rx.await),
            };
            match answer {
                Some(Ok(answer)) => {
                    guard.id = None;
                    let mut result = vec![answer.choice];
                    if let Some(text) = answer
                        .values
                        .as_ref()
                        .and_then(|v| v.get("text"))
                        .and_then(|v| v.as_str())
                    {
                        result.push(text.to_owned());
                    }
                    Ok(mlua::Variadic::from(result))
                }
                // Timed out, or the session closed: the default.
                _ => Ok::<_, String>(mlua::Variadic::from(vec![default])),
            }
        })
    })?;
    rb.set("ask", ask)?;
    rb_lua::doc::register(
        lua,
        FnDoc::sig(
            WHAT,
            "fun(q: { title: string, body: string?, options: { id: string, label: string }[], default: string, timeout_ms: integer?, edit: { label: string?, text: string, submit: string }? }): string, string?",
            "Ask the user of the callback's session and wait for the answer: the id of the option picked. With edit, its submit option also returns the edited text as a second value. With no client attached, in a run with nobody to ask, or after `timeout_ms`, it returns `default` at once. Needs the `ask` capability.",
        )
        .phase(Phase::Run)
        .is_async()
        .capability("ask")
        .vms(&[VmKind::Session]),
    )
}
