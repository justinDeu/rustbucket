//! Elicitation: a server asks the user for input, as a form to fill or a URL
//! to open (MCP 2025-11-25). The host decides how the user is asked, through
//! an [`Elicitor`]. Without one, every request is declined and the user
//! hears that it was.
//!
//! A form's schema is a flat object of primitive properties. It becomes
//! [`QuestionField`]s: strings with their format and length bounds, numbers
//! and integers with their range, booleans, and single choices from `enum`
//! or `oneOf`. A schema with anything else is declined, since the form could
//! not be filled.

use async_trait::async_trait;
use rb_schema::question::{FieldKind, QuestionField};
use serde_json::{Map, Value};

/// What a server asked.
#[derive(Clone, Debug, PartialEq)]
pub struct ElicitationRequest {
    pub server: String,
    pub message: String,
    /// The address to open, in URL mode.
    pub url: Option<String>,
    /// The form to fill, in form mode.
    pub fields: Vec<QuestionField>,
}

/// What the user decided.
#[derive(Clone, Debug, PartialEq)]
pub enum ElicitationAnswer {
    /// The form's values, or for a URL, consent to open it.
    Accept(Map<String, Value>),
    /// The user said no.
    Decline,
    /// The user dismissed it without a choice.
    Cancel,
    /// Nobody could be asked. The server is declined and the user hears
    /// what it asked.
    Unasked,
}

/// How a host puts a server's question to the user.
#[async_trait]
pub trait Elicitor: Send + Sync {
    async fn elicit(&self, request: ElicitationRequest) -> ElicitationAnswer;
}

/// Read an elicitation request: its message, and its URL or the fields of
/// its form. `Err` says why the form cannot be shown.
pub(crate) fn read_request(server: &str, params: &Value) -> Result<ElicitationRequest, String> {
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string);
    let fields = match (&url, params.get("requestedSchema")) {
        (Some(_), _) => Vec::new(),
        (None, Some(schema)) => form_fields(schema)?,
        (None, None) => Vec::new(),
    };
    Ok(ElicitationRequest {
        server: server.to_string(),
        message,
        url,
        fields,
    })
}

/// The fields of a form schema, by name: the schema reaches here as a JSON
/// value, which keeps no order of its properties.
pub fn form_fields(schema: &Value) -> Result<Vec<QuestionField>, String> {
    let properties = match schema.get("properties") {
        None => return Ok(Vec::new()),
        Some(Value::Object(properties)) => properties,
        Some(_) => return Err("its properties are not an object".to_string()),
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .map(|(name, property)| {
            Ok(QuestionField {
                name: name.clone(),
                title: text(property, "title"),
                description: text(property, "description"),
                kind: field_kind(name, property)?,
                required: required.contains(&name.as_str()),
                default: property.get("default").cloned(),
            })
        })
        .collect()
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn field_kind(name: &str, property: &Value) -> Result<FieldKind, String> {
    if let Some(values) = property.get("enum").and_then(Value::as_array) {
        let values: Vec<String> = values
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("{name} has a choice that is not text"))?;
        let labels: Vec<String> = property
            .get("enumNames")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .collect()
            })
            .filter(|labels: &Vec<String>| labels.len() == values.len())
            .unwrap_or_default();
        return Ok(FieldKind::Choice { values, labels });
    }
    if let Some(options) = property.get("oneOf").and_then(Value::as_array) {
        let mut values = Vec::new();
        let mut labels = Vec::new();
        for option in options {
            let value = option
                .get("const")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{name} has a choice that is not text"))?;
            values.push(value.to_string());
            labels.push(text(option, "title").unwrap_or_else(|| value.to_string()));
        }
        return Ok(FieldKind::Choice { values, labels });
    }
    let number = |key: &str| property.get(key).and_then(Value::as_f64);
    let integer = |key: &str| property.get(key).and_then(Value::as_i64);
    let length = |key: &str| property.get(key).and_then(Value::as_u64);
    match property.get("type").and_then(Value::as_str) {
        Some("string") => Ok(FieldKind::String {
            format: text(property, "format"),
            min_length: length("minLength"),
            max_length: length("maxLength"),
        }),
        Some("number") => Ok(FieldKind::Number {
            minimum: number("minimum"),
            maximum: number("maximum"),
        }),
        Some("integer") => Ok(FieldKind::Integer {
            minimum: integer("minimum"),
            maximum: integer("maximum"),
        }),
        Some("boolean") => Ok(FieldKind::Boolean),
        Some(other) => Err(format!(
            "{name} is of type {other}, which a form cannot hold"
        )),
        None => Err(format!("{name} has no type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_form_schema_becomes_fields() {
        let fields = form_fields(&json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "title": "Repository", "minLength": 1 },
                "stars": { "type": "integer", "minimum": 0 },
                "private": { "type": "boolean", "default": false },
                "label": { "type": "string", "enum": ["bug", "feature"], "enumNames": ["Bug", "Feature"] },
                "size": { "type": "string", "oneOf": [{ "const": "s", "title": "Small" }, { "const": "l" }] }
            },
            "required": ["name"]
        }))
        .unwrap();
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["label", "name", "private", "size", "stars"]);
        let field = |name: &str| fields.iter().find(|f| f.name == name).unwrap();
        assert!(field("name").required && !field("stars").required);
        assert_eq!(field("name").title.as_deref(), Some("Repository"));
        assert_eq!(
            field("stars").kind,
            FieldKind::Integer {
                minimum: Some(0),
                maximum: None
            }
        );
        assert_eq!(field("private").default, Some(json!(false)));
        assert_eq!(
            field("label").kind,
            FieldKind::Choice {
                values: vec!["bug".into(), "feature".into()],
                labels: vec!["Bug".into(), "Feature".into()],
            }
        );
        assert_eq!(
            field("size").kind,
            FieldKind::Choice {
                values: vec!["s".into(), "l".into()],
                labels: vec!["Small".into(), "l".into()],
            }
        );
    }

    #[test]
    fn a_field_a_form_cannot_hold_is_refused() {
        let error = form_fields(&json!({
            "type": "object",
            "properties": { "tags": { "type": "array", "items": { "type": "string" } } }
        }))
        .unwrap_err();
        assert!(error.contains("tags"), "{error}");
    }

    #[test]
    fn a_url_request_has_no_form() {
        let request = read_request(
            "github",
            &json!({ "mode": "url", "message": "Sign in", "url": "https://example.org/x", "elicitationId": "e1" }),
        )
        .unwrap();
        assert_eq!(request.url.as_deref(), Some("https://example.org/x"));
        assert!(request.fields.is_empty());
        assert_eq!(request.message, "Sign in");
    }
}
