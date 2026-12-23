//! Editing a call's input at its approval: which argument the user may
//! change, and the check that a client's edit changed only that one.

use serde_json::Value;

/// The argument a call to `tool` may have edited, whatever its input.
fn editable_field(tool: &str) -> Option<&'static str> {
    match tool {
        "shell" => Some("command"),
        "write_file" => Some("content"),
        "edit_file" => Some("new_string"),
        "exit_plan" => Some("plan"),
        _ => None,
    }
}

/// The argument of a call to `tool` with `input` that a client may offer for
/// editing before the user approves it, when there is one. The input must
/// hold it as text: an `edit_file` call in the `edits` form has no
/// `new_string`, so nothing on its card is editable. A client that edits
/// sends the whole input back, with this argument changed.
pub fn editable_input(tool: &str, input: &Value) -> Option<&'static str> {
    editable_field(tool).filter(|field| input.get(field).is_some_and(Value::is_string))
}

/// An input the user edited at the approval: the argument they changed and
/// the whole input the call runs with.
#[derive(Clone, Debug, PartialEq)]
pub struct EditedInput {
    pub field: String,
    pub input: Value,
}

/// Why `edited` cannot replace `original` as the input of a call to `tool`,
/// or the edit when it can. The edited argument must be text, and nothing
/// else may differ: a path or a flag changed here would run a call the
/// permission layer never judged.
pub fn check_edit(tool: &str, original: &Value, edited: &Value) -> Result<EditedInput, String> {
    let Some(field) = editable_input(tool, original) else {
        return Err(format!("the input of this {tool} call cannot be edited"));
    };
    let (Some(before), Some(after)) = (original.as_object(), edited.as_object()) else {
        return Err("an edited input must be a JSON object".to_string());
    };
    if !after.get(field).is_some_and(Value::is_string) {
        return Err(format!("the edited input has no text `{field}`"));
    }
    if tool == "exit_plan"
        && after[field]
            .as_str()
            .is_none_or(|plan| plan.trim().is_empty())
    {
        return Err("exit_plan requires a nonempty plan".into());
    }
    let same_rest = before.iter().filter(|(key, _)| *key != field).count()
        == after.iter().filter(|(key, _)| *key != field).count()
        && before
            .iter()
            .filter(|(key, _)| *key != field)
            .all(|(key, value)| after.get(key) == Some(value));
    if !same_rest {
        return Err(format!(
            "only `{field}` may change in an edited {tool} input"
        ));
    }
    Ok(EditedInput {
        field: field.to_string(),
        input: edited.clone(),
    })
}

/// What the model is told when the call ran with the user's version of an
/// argument. Short text is quoted so the model sees what ran.
pub(crate) fn edited_note(edited: &EditedInput) -> String {
    const QUOTE_MAX: usize = 400;
    let field = &edited.field;
    let mut note = format!(
        "The user edited the `{field}` argument before approving this call, so it ran \
         with their version and not yours."
    );
    if let Some(text) = edited.input.get(field).and_then(Value::as_str)
        && text.chars().count() <= QUOTE_MAX
    {
        note.push_str(&format!(" Their version:\n{text}"));
    }
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_editable_argument_may_change() {
        let original = json!({"command": "rm -r build", "timeout": 5});
        let ok = check_edit("shell", &original, &json!({"command": "ls", "timeout": 5}));
        assert_eq!(ok.unwrap().field, "command");

        for edited in [
            json!({"command": "ls", "timeout": 500}),
            json!({"command": "ls"}),
            json!({"command": "ls", "timeout": 5, "extra": true}),
            json!({"command": 7, "timeout": 5}),
            json!("ls"),
        ] {
            assert!(check_edit("shell", &original, &edited).is_err(), "{edited}");
        }
        assert!(check_edit("read_file", &json!({}), &json!({})).is_err());
    }

    /// An `edit_file` call in the `edits` form has no `new_string`: nothing
    /// on its card is editable, and a client cannot add the argument.
    #[test]
    fn a_multi_edit_call_has_nothing_to_edit() {
        let single = json!({"path": "a", "old_string": "x", "new_string": "y"});
        assert_eq!(editable_input("edit_file", &single), Some("new_string"));

        let multi = json!({"path": "a", "edits": [{"old_string": "x", "new_string": "y"}]});
        assert_eq!(editable_input("edit_file", &multi), None);
        let mut grafted = multi.clone();
        grafted["new_string"] = json!("z");
        assert!(check_edit("edit_file", &multi, &grafted).is_err());

        assert_eq!(editable_input("shell", &json!({"command": 3})), None);
    }

    #[test]
    fn the_note_quotes_a_short_edit_and_not_a_long_one() {
        let short = check_edit(
            "shell",
            &json!({"command": "a"}),
            &json!({"command": "ls -l"}),
        )
        .unwrap();
        assert!(edited_note(&short).ends_with("Their version:\nls -l"));
        let long = check_edit(
            "write_file",
            &json!({"path": "p", "content": "a"}),
            &json!({"path": "p", "content": "x".repeat(1000)}),
        )
        .unwrap();
        assert!(!edited_note(&long).contains("xxx"));
    }
}
