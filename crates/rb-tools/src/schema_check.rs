//! The JSON Schema subset a tool's `input_schema` may use, and the check of a
//! call's input against it.
//!
//! Written by hand because a tool defined in a script or a data file is the
//! only user: the subset is what a model reliably fills in and what a person
//! can read. A keyword outside it is an error when the tool registers, never
//! ignored, so a schema never promises a check that does not happen.
//!
//! Supported: `type` (`object`, `array`, `string`, `number`, `integer`,
//! `boolean`), `properties`, `required`, `additionalProperties` (a boolean or
//! a schema), `items`, `enum`, `minimum`, `maximum`, `minLength`,
//! `maxLength`, `minItems`, `maxItems`, `description`, `title` and `default`.
//! Tool inputs have an object root. Every schema names a `type` or an `enum`.
//!
//! [`normalize_input`] fills a `default` into an input that lacks the property,
//! so a tool reads the value the schema told the model about, and turns a
//! whole number a model wrote as `3.0` into the integer `3` where the schema
//! says integer, so a script does not format it as `3.0`.

use serde_json::{Map, Value};

/// How deep a schema may nest. Far past anything a model fills in.
const MAX_DEPTH: usize = 16;

const KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "description",
    "title",
    "default",
];

const TYPES: &[&str] = &["object", "array", "string", "number", "integer", "boolean"];

/// Bring a schema written in Lua to the form JSON Schema has. Lua cannot tell
/// an empty array from an empty object, so a `required` of `{}` is read as
/// the empty list it means. Applies to every nested schema.
pub fn normalize(schema: &mut Value) {
    let Some(map) = schema.as_object_mut() else {
        return;
    };
    if map
        .get("required")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        map.insert("required".to_string(), Value::Array(Vec::new()));
    }
    if let Some(Value::Object(properties)) = map.get_mut("properties") {
        for sub in properties.values_mut() {
            normalize(sub);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(sub) = map.get_mut(key) {
            normalize(sub);
        }
    }
}

/// Check that `schema` is inside the subset. The error names the keyword and
/// where it sits, as `input_schema.properties.path`.
pub fn check_schema(schema: &Value) -> Result<(), String> {
    let root = "input_schema";
    let Some(map) = schema.as_object() else {
        return Err(format!("{root}: must be an object"));
    };
    if map.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!("{root}: the root must have type \"object\""));
    }
    check(map, root, 0)
}

/// Validate a final answer schema. Unlike a tool call, an answer can be an
/// array, including an empty list of findings.
pub fn check_output_schema(schema: &Value) -> Result<(), String> {
    let Some(map) = schema.as_object() else {
        return Err("output_schema: must be an object".into());
    };
    if !matches!(
        map.get("type").and_then(Value::as_str),
        Some("object" | "array")
    ) {
        return Err("output_schema: root type must be object or array".into());
    }
    check(map, "output_schema", 0)
}

fn check(schema: &Map<String, Value>, at: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("{at}: nests deeper than {MAX_DEPTH} levels"));
    }
    for key in schema.keys() {
        if !KEYWORDS.contains(&key.as_str()) {
            return Err(format!(
                "{at}: unsupported keyword {key:?} (supported: {})",
                KEYWORDS.join(", ")
            ));
        }
    }
    let kind = match schema.get("type") {
        None => None,
        Some(Value::String(kind)) if TYPES.contains(&kind.as_str()) => Some(kind.as_str()),
        Some(Value::String(kind)) => {
            return Err(format!(
                "{at}.type: {kind:?} is not one of {}",
                TYPES.join(", ")
            ));
        }
        Some(_) => return Err(format!("{at}.type: must be one of {}", TYPES.join(", "))),
    };
    let enumeration = match schema.get("enum") {
        None => None,
        Some(Value::Array(values)) if !values.is_empty() => Some(values),
        Some(_) => return Err(format!("{at}.enum: must be a non-empty array")),
    };
    if kind.is_none() && enumeration.is_none() {
        return Err(format!("{at}: needs a \"type\" or an \"enum\""));
    }
    for key in ["description", "title"] {
        if schema.get(key).is_some_and(|value| !value.is_string()) {
            return Err(format!("{at}.{key}: must be a string"));
        }
    }
    let only = |keys: &[&str], kind_name: &str| -> Result<(), String> {
        for key in keys {
            if schema.contains_key(*key) && kind != Some(kind_name) {
                return Err(format!("{at}.{key}: only for type \"{kind_name}\""));
            }
        }
        Ok(())
    };
    only(
        &["properties", "required", "additionalProperties"],
        "object",
    )?;
    only(&["items", "minItems", "maxItems"], "array")?;
    only(&["minLength", "maxLength"], "string")?;
    for key in ["minimum", "maximum"] {
        if schema.contains_key(key) && !matches!(kind, Some("number" | "integer")) {
            return Err(format!(
                "{at}.{key}: only for type \"number\" or \"integer\""
            ));
        }
        if schema.get(key).is_some_and(|value| !value.is_number()) {
            return Err(format!("{at}.{key}: must be a number"));
        }
    }
    for key in ["minLength", "maxLength", "minItems", "maxItems"] {
        if schema
            .get(key)
            .is_some_and(|value| value.as_u64().is_none())
        {
            return Err(format!("{at}.{key}: must be a non-negative integer"));
        }
    }

    let properties = match schema.get("properties") {
        None => None,
        Some(Value::Object(properties)) => Some(properties),
        Some(_) => return Err(format!("{at}.properties: must be an object")),
    };
    if let Some(properties) = properties {
        for (name, sub) in properties {
            let here = format!("{at}.properties.{name}");
            let Some(sub) = sub.as_object() else {
                return Err(format!("{here}: must be an object"));
            };
            check(sub, &here, depth + 1)?;
        }
    }
    match schema.get("required") {
        None => {}
        Some(Value::Array(names)) => {
            for name in names {
                let Some(name) = name.as_str() else {
                    return Err(format!("{at}.required: must be an array of strings"));
                };
                if !properties.is_some_and(|properties| properties.contains_key(name)) {
                    return Err(format!(
                        "{at}.required: {name:?} is not declared in properties"
                    ));
                }
            }
        }
        Some(_) => return Err(format!("{at}.required: must be an array of strings")),
    }
    match schema.get("additionalProperties") {
        None | Some(Value::Bool(_)) => {}
        Some(Value::Object(sub)) => check(sub, &format!("{at}.additionalProperties"), depth + 1)?,
        Some(_) => {
            return Err(format!(
                "{at}.additionalProperties: must be a boolean or a schema"
            ));
        }
    }
    match schema.get("items") {
        None => {}
        Some(Value::Object(sub)) => check(sub, &format!("{at}.items"), depth + 1)?,
        Some(_) => return Err(format!("{at}.items: must be a schema")),
    }
    if let Some(values) = enumeration {
        for value in values {
            if let Some(kind) = kind {
                type_matches(kind, value).map_err(|reason| format!("{at}.enum: {reason}"))?;
            }
        }
    }
    if let Some(default) = schema.get("default") {
        validate_at(&Value::Object(schema.clone()), default, "default", 0)
            .map_err(|reason| format!("{at}.default: {reason}"))?;
    }
    Ok(())
}

/// Check `input` against `schema`, which passed [`check_schema`]. The error
/// is the first mismatch, as `input.items[2].name: expected string, got
/// number`.
pub fn validate(schema: &Value, input: &Value) -> Result<(), String> {
    validate_at(schema, input, "input", 0)
}

fn validate_at(schema: &Value, value: &Value, at: &str, depth: usize) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if depth > MAX_DEPTH {
        return Ok(());
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        type_matches(kind, value).map_err(|reason| format!("{at}: {reason}"))?;
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.contains(value)
    {
        let list: Vec<String> = allowed.iter().map(Value::to_string).collect();
        return Err(format!("{at}: {value} is not one of {}", list.join(", ")));
    }
    match value {
        Value::Object(map) => validate_object(schema, map, at, depth),
        Value::Array(items) => {
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                return Err(format!(
                    "{at}: needs at least {min} items, has {}",
                    items.len()
                ));
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                return Err(format!(
                    "{at}: allows at most {max} items, has {}",
                    items.len()
                ));
            }
            if let Some(item) = schema.get("items") {
                for (index, element) in items.iter().enumerate() {
                    validate_at(item, element, &format!("{at}[{index}]"), depth + 1)?;
                }
            }
            Ok(())
        }
        Value::String(text) => {
            let length = text.chars().count() as u64;
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
                && length < min
            {
                return Err(format!(
                    "{at}: needs at least {min} characters, has {length}"
                ));
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
                && length > max
            {
                return Err(format!(
                    "{at}: allows at most {max} characters, has {length}"
                ));
            }
            Ok(())
        }
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or(f64::NAN);
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                && number < min
            {
                return Err(format!("{at}: must be at least {min}, got {number}"));
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                && number > max
            {
                return Err(format!("{at}: must be at most {max}, got {number}"));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_object(
    schema: &Map<String, Value>,
    map: &Map<String, Value>,
    at: &str,
    depth: usize,
) -> Result<(), String> {
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(Value::Array(required)) = schema.get("required") {
        for name in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(name) {
                return Err(format!("{at}: missing required property {name:?}"));
            }
        }
    }
    for (name, value) in map {
        let here = child_path(at, name);
        if let Some(sub) = properties.and_then(|properties| properties.get(name)) {
            validate_at(sub, value, &here, depth + 1)?;
            continue;
        }
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {
                let known: Vec<&str> = properties
                    .map(|properties| properties.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                let allowed = if known.is_empty() {
                    "it takes no properties".to_string()
                } else {
                    format!("it takes {}", known.join(", "))
                };
                return Err(format!("{at}: unexpected property {name:?}, {allowed}"));
            }
            Some(sub @ Value::Object(_)) => validate_at(sub, value, &here, depth + 1)?,
            _ => {}
        }
    }
    Ok(())
}

fn child_path(at: &str, name: &str) -> String {
    format!("{at}.{name}")
}

fn type_matches(kind: &str, value: &Value) -> Result<(), String> {
    let ok = match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "number" => value.is_number(),
        "integer" => match value {
            Value::Number(number) => {
                number.is_i64()
                    || number.is_u64()
                    || number
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("expected {kind}, got {}", describe(value)))
    }
}

fn describe(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Put each `default` the schema declares into `input` where the property is
/// missing, in nested objects too, and make a whole float an integer where the
/// schema says integer. Leaves the rest alone.
pub fn normalize_input(schema: &Value, input: &mut Value) {
    apply(schema, input, 0);
}

fn apply(schema: &Value, value: &mut Value, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    let Some(schema) = schema.as_object() else {
        return;
    };
    match value {
        Value::Object(map) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            for (name, sub) in properties {
                if !map.contains_key(name)
                    && let Some(default) = sub.get("default")
                {
                    map.insert(name.clone(), default.clone());
                }
                if let Some(present) = map.get_mut(name) {
                    apply(sub, present, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            if let Some(item) = schema.get("items") {
                for element in items {
                    apply(item, element, depth + 1);
                }
            }
        }
        Value::Number(number) => {
            let whole = number
                .as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0 && f.abs() < 9e15);
            if schema.get("type").and_then(Value::as_str) == Some("integer")
                && number.is_f64()
                && let Some(whole) = whole
            {
                *value = Value::from(whole as i64);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "a file", "minLength": 1},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 10},
                "mode": {"type": "string", "enum": ["fast", "slow"]},
                "tags": {"type": "array", "items": {"type": "string"}, "maxItems": 2},
                "opts": {
                    "type": "object",
                    "properties": {"deep": {"type": "boolean", "default": false}},
                    "additionalProperties": false
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    #[test]
    fn a_schema_in_the_subset_passes() {
        check_schema(&schema()).unwrap();
        check_schema(&json!({"type": "object"})).unwrap();
    }

    #[test]
    fn an_empty_required_from_lua_reads_as_the_empty_list() {
        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "object", "properties": {}, "required": {}}},
            "required": {}
        });
        normalize(&mut schema);
        assert_eq!(schema["required"], json!([]));
        assert_eq!(schema["properties"]["a"]["required"], json!([]));
        check_schema(&schema).unwrap();
    }

    #[test]
    fn a_keyword_outside_the_subset_is_an_error_that_names_it_and_where() {
        for keyword in ["oneOf", "$ref", "pattern", "format", "allOf", "$schema"] {
            let mut bad = schema();
            bad["properties"]["path"][keyword] = json!("x");
            let error = check_schema(&bad).unwrap_err();
            assert!(error.contains(keyword), "{error}");
            assert!(error.contains("input_schema.properties.path"), "{error}");
        }
    }

    #[test]
    fn the_root_must_be_an_object_with_a_declared_shape() {
        assert!(check_schema(&json!("x")).is_err());
        assert!(check_schema(&json!({"type": "string"})).is_err());
        assert!(check_schema(&json!({})).is_err());
        let error = check_schema(&json!({"type": "object", "properties": {"a": {}}})).unwrap_err();
        assert!(error.contains("properties.a"), "{error}");
        let error = check_schema(&json!({
            "type": "object", "properties": {"a": {"type": "str"}}
        }))
        .unwrap_err();
        assert!(error.contains("\"str\""), "{error}");
    }

    #[test]
    fn a_keyword_on_the_wrong_type_and_a_dangling_required_are_errors() {
        let error = check_schema(&json!({
            "type": "object",
            "properties": {"a": {"type": "string", "minimum": 1}}
        }))
        .unwrap_err();
        assert!(error.contains("minimum"), "{error}");
        let error = check_schema(&json!({
            "type": "object", "properties": {}, "required": ["ghost"]
        }))
        .unwrap_err();
        assert!(error.contains("ghost"), "{error}");
    }

    #[test]
    fn a_default_that_breaks_its_own_schema_is_an_error() {
        let error = check_schema(&json!({
            "type": "object",
            "properties": {"n": {"type": "integer", "default": "ten"}}
        }))
        .unwrap_err();
        assert!(error.contains("properties.n.default"), "{error}");
    }

    #[test]
    fn a_schema_nested_past_the_limit_is_an_error() {
        let mut deep = json!({"type": "string"});
        for _ in 0..20 {
            deep = json!({"type": "object", "properties": {"a": deep}});
        }
        assert!(check_schema(&deep).unwrap_err().contains("deeper"));
    }

    #[test]
    fn valid_input_passes() {
        validate(
            &schema(),
            &json!({"path": "a", "limit": 3, "tags": ["x"], "opts": {"deep": true}}),
        )
        .unwrap();
        // A whole float is an integer, a model writes 3.0 now and then.
        validate(&schema(), &json!({"path": "a", "limit": 3.0})).unwrap();
    }

    #[test]
    fn each_mismatch_names_its_path_and_reason() {
        let cases = [
            (json!({}), "input: missing required property \"path\""),
            (
                json!({"path": 3}),
                "input.path: expected string, got number",
            ),
            (
                json!({"path": ""}),
                "input.path: needs at least 1 characters",
            ),
            (
                json!({"path": "a", "limit": 2.5}),
                "input.limit: expected integer, got number",
            ),
            (
                json!({"path": "a", "limit": 0}),
                "input.limit: must be at least 1",
            ),
            (
                json!({"path": "a", "limit": 101}),
                "input.limit: must be at most 100",
            ),
            (
                json!({"path": "a", "mode": "medium"}),
                "input.mode: \"medium\" is not one of \"fast\", \"slow\"",
            ),
            (
                json!({"path": "a", "tags": ["x", 1]}),
                "input.tags[1]: expected string, got number",
            ),
            (
                json!({"path": "a", "tags": ["x", "y", "z"]}),
                "input.tags: allows at most 2 items, has 3",
            ),
            (
                json!({"path": "a", "opts": {"deep": "yes"}}),
                "input.opts.deep: expected boolean, got string",
            ),
            (
                json!({"path": "a", "opts": {"extra": 1}}),
                "input.opts: unexpected property \"extra\", it takes deep",
            ),
            (
                json!({"path": "a", "nope": 1}),
                "input: unexpected property \"nope\", it takes limit, mode, opts, path, tags",
            ),
            (json!(null), "input: expected object, got null"),
            (json!("text"), "input: expected object, got string"),
        ];
        for (input, expected) in cases {
            let error = validate(&schema(), &input).unwrap_err();
            assert!(error.starts_with(expected), "{input}: {error}");
        }
    }

    #[test]
    fn null_is_not_a_missing_property() {
        let error = validate(&schema(), &json!({"path": "a", "limit": null})).unwrap_err();
        assert_eq!(error, "input.limit: expected integer, got null");
    }

    #[test]
    fn an_additional_properties_schema_checks_the_extras() {
        let schema = json!({
            "type": "object",
            "additionalProperties": {"type": "string"}
        });
        validate(&schema, &json!({"a": "x"})).unwrap();
        let error = validate(&schema, &json!({"a": 1})).unwrap_err();
        assert!(error.starts_with("input.a: expected string"), "{error}");
    }

    #[test]
    fn a_whole_float_becomes_an_integer_where_the_schema_says_integer() {
        let mut input = json!({"path": "a", "limit": 3.0, "tags": []});
        normalize_input(&schema(), &mut input);
        assert!(input["limit"].is_i64() && input["limit"] == 3);
        let mut fraction = json!({"path": "a", "limit": 2.5});
        normalize_input(&schema(), &mut fraction);
        assert_eq!(
            fraction["limit"], 2.5,
            "a real fraction stays and fails validation"
        );
    }

    #[test]
    fn defaults_fill_missing_properties_and_leave_the_rest() {
        let mut input = json!({"path": "a", "opts": {}});
        normalize_input(&schema(), &mut input);
        assert_eq!(
            input,
            json!({"path": "a", "limit": 10, "opts": {"deep": false}})
        );
        let mut given = json!({"path": "a", "limit": 5});
        normalize_input(&schema(), &mut given);
        assert_eq!(given["limit"], 5);
        let mut text = json!("not an object");
        normalize_input(&schema(), &mut text);
        assert_eq!(text, "not an object");
    }
}
