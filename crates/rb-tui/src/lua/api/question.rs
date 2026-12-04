//! `rb.ui.question`: the view-model of the question in front, and the answer
//! API. Any UI half may read a card and answer it: the daemon checks every
//! answer against its question whoever sends it, and a refused answer leaves
//! the question waiting, told as an error event.

use super::super::*;
use super::effects::UiEffect;
use super::statusline::ui_doc;
use rb_lua::doc::bind;

/// What an answer call returns: `true`, or `nil` with the reason.
type Sent = (Option<bool>, Option<String>);

fn refused(reason: String) -> Sent {
    (None, Some(reason))
}

fn sent() -> Sent {
    (Some(true), None)
}

/// The waiting question `id`, as the table holds it.
fn entry(table: &crate::runtime::QuestionTable, id: &str) -> Option<crate::runtime::QuestionEntry> {
    table.entries.iter().find(|entry| entry.id == id).cloned()
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let question = lua.create_table()?;

    {
        let table = registries.questions.clone();
        bind(
            lua,
            &question,
            ui_doc(
                "rb.ui.question.view",
                "fun(): table",
                "The view-model of the question in front, or `nil` when none waits. Built in Rust \
                 from the question (`v = 1`): `id`, `kind` (`trust`, `grant`, `plugin`, \
                 `elicitation` or `model`), `title`, `body`, `source`, `url`, `default`, \
                 `options` (`{ { id, label, submits } }`), `fields` (`{ { name, title, \
                 description, type, required, default, values, labels, min, max, format } }`) \
                 and, for the model's `ask`, `items` (`{ { header, question, type, options = { \
                 { label, description, preview, recommended } }, allow_other, placeholder, \
                 multiline } }`). The card's own state (what is picked, what is typed) belongs \
                 to whoever draws it.",
            ),
            move |lua, ()| {
                let table = table.lock().map_err(lock_err)?;
                match table.entries.first() {
                    Some(front) => json_to_lua_value(lua, &front.vm),
                    None => Ok(Value::Nil),
                }
            },
        )?;
    }

    {
        let (table, effects) = (registries.questions.clone(), registries.effects.clone());
        bind(
            lua,
            &question,
            ui_doc(
                "rb.ui.question.answer",
                "fun(id: string, answer: { choice: string, values: table? }): boolean, string?",
                "Answer the waiting question `id` with `choice`, one of its option ids, and the \
                 option's `values` when it submits them: for a question of kind `model`, \
                 `values = { answers = { ... } }`, one entry per item in order (`answer`, with \
                 `other` and `note` where they go). Returns `true` when the answer was sent, or \
                 `nil, err` when no such question waits or the answer is not one a call can \
                 send. The daemon checks every answer against its question; a refused answer \
                 leaves the question waiting and arrives as an error. `decline` sends the \
                 default instead.",
            ),
            move |_, (id, answer): (String, Table)| -> mlua::Result<Sent> {
                let who = "rb.ui.question.answer";
                let table = table.lock().map_err(lock_err)?;
                let Some(found) = entry(&table, &id) else {
                    return Ok(refused(format!("{who}: no question '{id}' is waiting")));
                };
                let Ok(choice) = answer.get::<String>("choice") else {
                    return Ok(refused(format!(
                        "{who}: the answer needs a `choice`: one of {}",
                        found.choices.join(", ")
                    )));
                };
                if !found.choices.contains(&choice) {
                    return Ok(refused(format!(
                        "{who}: question '{id}' has no option '{choice}': it has {}",
                        found.choices.join(", ")
                    )));
                }
                let values = match answer.get::<Option<Value>>("values")? {
                    None | Some(Value::Nil) => None,
                    Some(Value::Table(values)) => {
                        match lua_value_to_json_serde(Value::Table(values)) {
                            Ok(value) if value.is_object() => value.as_object().cloned(),
                            Ok(_) => {
                                return Ok(refused(format!(
                                    "{who}: `values` must be a table of named values"
                                )));
                            }
                            Err(e) => {
                                return Ok(refused(format!("{who}: `values`: {e}")));
                            }
                        }
                    }
                    Some(_) => {
                        return Ok(refused(format!(
                            "{who}: `values` must be a table of named values"
                        )));
                    }
                };
                drop(table);
                effects.push(UiEffect::AnswerQuestion { id, choice, values });
                Ok(sent())
            },
        )?;
    }

    {
        let (table, effects) = (registries.questions.clone(), registries.effects.clone());
        bind(
            lua,
            &question,
            ui_doc(
                "rb.ui.question.decline",
                "fun(id: string): boolean, string?",
                "Answer the waiting question `id` with its default: what a run with nobody to \
                 ask picks, and what the card's Esc sends. Returns `true`, or `nil, err` when \
                 no such question waits.",
            ),
            move |_, id: String| -> mlua::Result<Sent> {
                let who = "rb.ui.question.decline";
                let table = table.lock().map_err(lock_err)?;
                let Some(found) = entry(&table, &id) else {
                    return Ok(refused(format!("{who}: no question '{id}' is waiting")));
                };
                drop(table);
                effects.push(UiEffect::AnswerQuestion {
                    id,
                    choice: found.default,
                    values: None,
                });
                Ok(sent())
            },
        )?;
    }

    ui.set("question", question)?;
    Ok(())
}
