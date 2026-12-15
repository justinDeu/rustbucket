//! A plugin's typed options (plugins 3.2): the schema in the manifest's
//! `config` table, and the merge of the layers that set them.
//!
//! Options merge in this order, later wins: the manifest defaults, then the
//! `opts` of each enable layer, lowest layer first. `rb.plugin.configure`
//! calls, the last two sources, are the loader's: it merges them into the
//! result of [`merge`] through [`OptionSpec::check`].

use serde_json::{Map, Number, Value};
use std::collections::BTreeMap;

/// An option key: a lowercase letter, then lowercase letters, digits or `_`.
pub fn valid_option_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// The marker a function value has in the JSON an option map holds. Its
/// value is a string made of the VM's nonce and an id. A
/// function cannot cross VMs, and the JSON of `PluginInfo` is for the
/// clients, so the option maps of one VM hold `{"$rb_fn": id}` where a
/// function is, and [`crate::opt_value`] swaps the real function in and out
/// at the Lua boundary. The public form of the options has none.
pub const FN_KEY: &str = "$rb_fn";

/// Whether `value` is the marker of a function value.
pub fn is_fn(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == 1 && map.get(FN_KEY).is_some_and(Value::is_string))
}

/// `value` for a message: a function by name, anything else as JSON, cut
/// short.
fn shown_value(value: &Value) -> String {
    if is_fn(value) {
        return "a function".to_string();
    }
    let text = value.to_string();
    if text.chars().count() > 120 {
        let cut: String = text.chars().take(120).collect();
        format!("{cut}...")
    } else {
        text
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum OptionType {
    String,
    Integer,
    Number,
    Boolean,
    Enum(Vec<String>),
    /// A list of values of one type.
    List(Box<OptionSpec>),
    /// A Lua function. It has no JSON form.
    Function,
    /// A table with named fields, each its own spec.
    Table(BTreeMap<String, OptionSpec>),
    /// A table of string keys, every value of one type.
    Map(Box<OptionSpec>),
    /// Anything.
    Any,
}

/// One option of a manifest's `config` table, or a field, item or value of
/// one.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionSpec {
    pub key: String,
    pub ty: OptionType,
    /// `None` and `null` both mean the option has no value until a layer
    /// gives one.
    pub default: Option<Value>,
    pub description: String,
    /// Optional presentation hint consumed by the settings window.
    pub editor: Option<&'static str>,
    pub sensitive: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

const SPEC_KEYS: &[&str] = &[
    "type",
    "default",
    "description",
    "editor",
    "values",
    "min",
    "max",
    "sensitive",
    "items",
    "fields",
];

/// What checking a value found besides a refusal: a nested field that fell
/// back to its default (an error) or a key the schema does not know (a
/// warning).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub error: bool,
    pub message: String,
}

/// How a value is checked. `hide` says an enclosing option is sensitive: no
/// message quotes a value. `option` is the `rb.opt` reading of the spec
/// ([`OptionSpec::check_option`]), not a plugin layer's.
#[derive(Clone, Copy)]
struct Mode {
    hide: bool,
    option: bool,
}

impl OptionSpec {
    /// The spec at `path` in the manifest. Mistakes go to `errors`, and the
    /// option is dropped.
    pub fn parse(key: &str, value: &Value, path: &str, errors: &mut Vec<String>) -> Option<Self> {
        Self::parse_nested(key, value, path, errors, true)
    }

    /// A nested spec: a bare type word (`"string"`) or a spec object.
    fn parse_nested(
        key: &str,
        value: &Value,
        path: &str,
        errors: &mut Vec<String>,
        top: bool,
    ) -> Option<Self> {
        match value {
            Value::String(word) => {
                let object = serde_json::json!({ "type": word });
                Self::parse_at(key, &object, path, errors, top)
            }
            other => Self::parse_at(key, other, path, errors, top),
        }
    }

    fn parse_at(
        key: &str,
        value: &Value,
        path: &str,
        errors: &mut Vec<String>,
        top: bool,
    ) -> Option<Self> {
        let Some(map) = value.as_object() else {
            errors.push(format!("{path}: expected an object"));
            return None;
        };
        let before = errors.len();
        for name in map.keys() {
            if !SPEC_KEYS.contains(&name.as_str()) {
                errors.push(format!("unknown key \"{path}.{name}\""));
            }
        }
        let word = match map.get("type").and_then(Value::as_str) {
            Some(word) => word,
            None => {
                errors.push(format!("{path}.type: required, a string"));
                return None;
            }
        };
        let ty = match word {
            "string" => OptionType::String,
            "integer" => OptionType::Integer,
            "number" => OptionType::Number,
            "boolean" => OptionType::Boolean,
            "function" => OptionType::Function,
            "any" => OptionType::Any,
            "enum" => match map.get("values").and_then(Value::as_array) {
                Some(values) if !values.is_empty() => {
                    let words: Vec<String> = values
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    if words.len() != values.len() {
                        errors.push(format!("{path}.values: expected strings"));
                    }
                    OptionType::Enum(words)
                }
                _ => {
                    errors.push(format!("{path}.values: an enum lists its values"));
                    return None;
                }
            },
            "list" => match map.get("items") {
                None => OptionType::List(Box::new(Self::bare("", OptionType::String))),
                Some(items) => {
                    let item =
                        Self::parse_nested("", items, &format!("{path}.items"), errors, false)?;
                    OptionType::List(Box::new(item))
                }
            },
            "map" => match map.get("values") {
                None => OptionType::Map(Box::new(Self::bare("", OptionType::Any))),
                Some(values) => {
                    let item =
                        Self::parse_nested("", values, &format!("{path}.values"), errors, false)?;
                    OptionType::Map(Box::new(item))
                }
            },
            "table" => match map.get("fields") {
                Some(Value::Object(fields)) => {
                    let mut out = BTreeMap::new();
                    for (name, field) in fields {
                        let at = format!("{path}.fields.{name}");
                        if let Some(spec) = Self::parse_nested(name, field, &at, errors, false) {
                            out.insert(name.clone(), spec);
                        }
                    }
                    OptionType::Table(out)
                }
                _ => {
                    errors.push(format!(
                        "{path}.fields: a table lists its fields, an object of name to spec"
                    ));
                    return None;
                }
            },
            other => {
                errors.push(format!(
                    "{path}.type: {other:?} is not one of string, integer, number, boolean, \
                     enum, list, function, table, map, any"
                ));
                return None;
            }
        };
        if map.contains_key("values") && !matches!(ty, OptionType::Enum(_) | OptionType::Map(_)) {
            errors.push(format!("{path}.values: only an enum or a map has values"));
        }
        if map.contains_key("items") && !matches!(ty, OptionType::List(_)) {
            errors.push(format!("{path}.items: only a list has items"));
        }
        if map.contains_key("fields") && !matches!(ty, OptionType::Table(_)) {
            errors.push(format!("{path}.fields: only a table has fields"));
        }
        let numeric = matches!(ty, OptionType::Integer | OptionType::Number);
        let bound = |name: &str, errors: &mut Vec<String>| -> Option<f64> {
            let value = map.get(name)?;
            if !numeric {
                errors.push(format!(
                    "{path}.{name}: only a number or integer has a range"
                ));
                return None;
            }
            let number = value.as_f64();
            if number.is_none() {
                errors.push(format!("{path}.{name}: expected a number"));
            }
            number
        };
        let min = bound("min", errors);
        let max = bound("max", errors);
        if let (Some(min), Some(max)) = (min, max)
            && min > max
        {
            errors.push(format!("{path}: min is above max"));
        }
        let sensitive = match map.get("sensitive") {
            None => false,
            Some(_) if !top => {
                errors.push(format!(
                    "{path}.sensitive: only a top-level option is sensitive"
                ));
                false
            }
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                errors.push(format!("{path}.sensitive: expected true or false"));
                false
            }
        };
        let description = match map.get("description") {
            None => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                errors.push(format!("{path}.description: expected a string"));
                String::new()
            }
        };
        let editor = match map.get("editor") {
            None => None,
            Some(Value::String(name)) if name == "model" && ty == OptionType::String => {
                Some("model")
            }
            Some(_) => {
                errors.push(format!("{path}.editor: expected model on a string option"));
                None
            }
        };
        let mut spec = Self {
            editor,
            key: key.to_string(),
            ty,
            default: None,
            description,
            sensitive,
            min,
            max,
        };
        match map.get("default") {
            None | Some(Value::Null) => {}
            Some(_) if matches!(spec.ty, OptionType::Function) => {
                errors.push(format!("{path}.default: a function has no JSON default"));
            }
            Some(default) => match spec.check(default) {
                Ok(default) => spec.default = Some(default),
                Err(reason) => errors.push(format!("{path}.default: {}", spec.shown(reason))),
            },
        }
        (errors.len() == before).then_some(spec)
    }

    /// A spec of just a type, for an item or a value.
    fn bare(key: &str, ty: OptionType) -> Self {
        Self {
            key: key.to_string(),
            ty,
            default: None,
            description: String::new(),
            editor: None,
            sensitive: false,
            min: None,
            max: None,
        }
    }

    /// The value the option has before any layer: its `default`, or, for a
    /// table, the defaults of its fields when any has one.
    pub fn default_value(&self) -> Option<Value> {
        if let Some(default) = &self.default {
            return Some(default.clone());
        }
        match &self.ty {
            OptionType::Table(fields) => {
                let defaults: Map<String, Value> = fields
                    .iter()
                    .filter_map(|(name, field)| Some((name.clone(), field.default_value()?)))
                    .collect();
                (!defaults.is_empty()).then_some(Value::Object(defaults))
            }
            _ => None,
        }
    }

    /// Whether a later layer's table adds to the earlier one's, key by key,
    /// as `vim.tbl_deep_extend` does, and not replaces it.
    fn merges(&self) -> bool {
        matches!(
            self.ty,
            OptionType::Table(_) | OptionType::Map(_) | OptionType::Any
        )
    }

    /// `value` if it is a valid value of this option, else why not. The
    /// value comes back as the option holds it: an integer-valued number of
    /// an integer option is an integer, and a table has the defaults of its
    /// fields. A nested field of the wrong type is a refusal here.
    pub fn check(&self, value: &Value) -> Result<Value, String> {
        let mut findings = Vec::new();
        let checked = self.check_into(value, &self.key, &mut findings)?;
        match findings.into_iter().find(|f| f.error) {
            Some(first) => Err(first.message),
            None => Ok(checked),
        }
    }

    /// The value of a `rb.opt` option this spec declares: a value of the
    /// wrong type is an error naming the value's path (`ui.spinner.frames[2]`,
    /// `ui.spinner: expected a table`), a key a table does not declare is a
    /// warning naming its path and is dropped, and the marker of a parked
    /// function ([`crate::config::take_function`]) is valid wherever a value
    /// stands. Fields without a value keep the defaults the spec gives.
    pub fn check_option(
        &self,
        value: &Value,
        path: &str,
        warnings: &mut Vec<String>,
    ) -> Result<Value, String> {
        let mode = Mode {
            hide: self.sensitive,
            option: true,
        };
        let mut findings = Vec::new();
        let checked = self.check_inner(value, path, mode, &mut findings);
        if let Some(first) = findings.iter().find(|f| f.error) {
            return Err(first.message.clone());
        }
        warnings.extend(
            findings
                .iter()
                .filter(|f| !f.error)
                .map(|f| f.message.clone()),
        );
        checked.map_err(|reason| format!("{path}: {reason}"))
    }

    /// [`check`](Self::check) where a field of a table that is of the wrong
    /// type is not a refusal of the table: it is an error finding, and the
    /// field has its default. A key a table does not declare is kept, with a
    /// warning finding. `path` names the value in messages.
    pub fn check_into(
        &self,
        value: &Value,
        path: &str,
        findings: &mut Vec<Finding>,
    ) -> Result<Value, String> {
        self.check_inner(
            value,
            path,
            Mode {
                hide: self.sensitive,
                option: false,
            },
            findings,
        )
    }

    /// [`check_into`](Self::check_into), where `hide` says an enclosing
    /// option is sensitive: no message quotes a value.
    fn check_inner(
        &self,
        value: &Value,
        path: &str,
        mode: Mode,
        findings: &mut Vec<Finding>,
    ) -> Result<Value, String> {
        let hide = mode.hide;
        if mode.option && crate::config::is_function_marker(value) {
            // A `rb.opt` value may be a function wherever a value stands. It
            // is the marker the option setter parks the function under;
            // evaluating it is the reader's work.
            return Ok(value.clone());
        }
        match &self.ty {
            OptionType::String => match value {
                Value::String(_) => Ok(value.clone()),
                _ => Err("expected a string".to_string()),
            },
            OptionType::Boolean => match value {
                Value::Bool(_) => Ok(value.clone()),
                _ => Err("expected true or false".to_string()),
            },
            OptionType::Integer => {
                let number = match value {
                    Value::Number(n) if n.is_i64() || n.is_u64() => n.as_f64(),
                    Value::Number(n) => n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15),
                    _ => None,
                };
                let Some(number) = number else {
                    return Err("expected an integer".to_string());
                };
                self.in_range(number)?;
                Ok(Value::Number(Number::from(number as i64)))
            }
            OptionType::Number => {
                let Some(number) = value.as_f64() else {
                    return Err("expected a number".to_string());
                };
                self.in_range(number)?;
                Ok(value.clone())
            }
            OptionType::Enum(values) => match value.as_str() {
                Some(word) if values.iter().any(|v| v == word) => Ok(value.clone()),
                Some(word) => Err(format!(
                    "unknown value {word:?}, expected one of {}",
                    values.join(", ")
                )),
                None => Err(format!("expected one of {}", values.join(", "))),
            },
            OptionType::Function => {
                if is_fn(value) {
                    Ok(value.clone())
                } else {
                    Err("expected a function".to_string())
                }
            }
            OptionType::Any => Ok(value.clone()),
            OptionType::List(item) => {
                // Lua cannot tell `{}` from an empty list.
                let empty = Vec::new();
                let items = match value {
                    Value::Array(items) => items,
                    Value::Object(map) if map.is_empty() => &empty,
                    _ => return Err("expected a list".to_string()),
                };
                let mut out = Vec::with_capacity(items.len());
                for (at, element) in items.iter().enumerate() {
                    let element_path = format!("{path}[{}]", at + 1);
                    match item.check_inner(element, &element_path, mode, findings) {
                        Ok(checked) => out.push(checked),
                        Err(reason) if mode.option => {
                            findings.push(Finding {
                                error: true,
                                message: format!("{element_path}: {reason}"),
                            });
                            return Ok(Value::Array(out));
                        }
                        Err(reason) => return Err(format!("item {}: {reason}", at + 1)),
                    }
                }
                Ok(Value::Array(out))
            }
            OptionType::Map(inner) => {
                let Some(map) = as_table(value) else {
                    return Err("expected a table".to_string());
                };
                let mut out = Map::new();
                for (name, element) in &map {
                    let element_path = format!("{path}.{name}");
                    match inner.check_inner(element, &element_path, mode, findings) {
                        Ok(checked) => {
                            out.insert(name.clone(), checked);
                        }
                        Err(reason) if mode.option => {
                            findings.push(Finding {
                                error: true,
                                message: format!("{element_path}: {reason}"),
                            });
                        }
                        Err(reason) => return Err(format!("{name}: {reason}")),
                    }
                }
                Ok(Value::Object(out))
            }
            OptionType::Table(fields) => {
                let Some(map) = as_table(value) else {
                    return Err("expected a table".to_string());
                };
                let mut out = Map::new();
                for (name, element) in &map {
                    let field_path = format!("{path}.{name}");
                    let Some(field) = fields.get(name) else {
                        if mode.option {
                            // A `rb.opt` key the spec does not declare is the
                            // user's typo: dropped, with a warning that names it.
                            findings.push(Finding {
                                error: false,
                                message: format!("{field_path}: no such field, dropped"),
                            });
                            continue;
                        }
                        findings.push(Finding {
                            error: false,
                            message: format!(
                                "{field_path}: no such field. Passed on to the plugin as given"
                            ),
                        });
                        out.insert(name.clone(), element.clone());
                        continue;
                    };
                    if element.is_null() {
                        continue;
                    }
                    match field.check_inner(element, &field_path, mode, findings) {
                        Ok(checked) => {
                            out.insert(name.clone(), checked);
                        }
                        Err(reason) => findings.push(Finding {
                            error: true,
                            message: format!(
                                "{field_path}: {}{}. Using {}",
                                if hide {
                                    "not a valid value".to_string()
                                } else {
                                    reason
                                },
                                if hide {
                                    String::new()
                                } else {
                                    format!(", got {}", shown_value(element))
                                },
                                match field.default_value() {
                                    Some(default) => shown_value(&default),
                                    None => "no value".to_string(),
                                }
                            ),
                        }),
                    }
                }
                for (name, field) in fields {
                    if !out.contains_key(name)
                        && let Some(default) = field.default_value()
                    {
                        out.insert(name.clone(), default);
                    }
                }
                Ok(Value::Object(out))
            }
        }
    }

    /// A reason `check` gave, as a diagnostic may carry it. Some reasons
    /// quote the value (an enum word, a number against its range), so a
    /// sensitive option says only that the value is not valid.
    fn shown(&self, reason: String) -> String {
        if self.sensitive {
            "not a valid value".to_string()
        } else {
            reason
        }
    }

    fn in_range(&self, number: f64) -> Result<(), String> {
        if let Some(min) = self.min
            && number < min
        {
            return Err(format!("{number} is below the minimum {min}"));
        }
        if let Some(max) = self.max
            && number > max
        {
            return Err(format!("{number} is above the maximum {max}"));
        }
        Ok(())
    }
}

/// An object, or the empty list Lua makes of `{}`.
fn as_table(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(map) if !is_fn(value) => Some(map.clone()),
        Value::Array(list) if list.is_empty() => Some(Map::new()),
        _ => None,
    }
}

/// `later` on top of `earlier`: two objects merge key by key, recursively,
/// and anything else is `later`.
pub fn deep_merge(earlier: &Value, later: &Value) -> Value {
    match (earlier, later) {
        (Value::Object(a), Value::Object(b)) if !is_fn(earlier) && !is_fn(later) => {
            let mut out = a.clone();
            for (key, value) in b {
                let merged = match a.get(key) {
                    Some(before) => deep_merge(before, value),
                    None => value.clone(),
                };
                out.insert(key.clone(), merged);
            }
            Value::Object(out)
        }
        // An empty table is `{}`, whether Lua made an object or a list of it.
        (Value::Object(_), Value::Array(list)) if list.is_empty() => earlier.clone(),
        _ => later.clone(),
    }
}

/// The options of one layer: where they came from, for messages, and what
/// they set.
pub struct OptionLayer<'a> {
    pub layer: &'a str,
    pub opts: &'a Map<String, Value>,
}

/// Something a layer set that the merge did not take as given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionProblem {
    pub key: String,
    pub layer: String,
    pub message: String,
    /// A value of the wrong type is an error. A key the schema does not
    /// know is a warning: it is kept and passed to the plugin.
    pub error: bool,
    /// The whole value was refused and the key kept what it had. False for
    /// a nested field that fell back to its default inside a value that
    /// stands.
    pub rejected: bool,
}

#[derive(Debug, Default)]
pub struct MergedOptions {
    /// Every option with a value, sensitive ones included. For the plugin's
    /// own code.
    pub all: Map<String, Value>,
    /// What `PluginInfo.opts` carries: `all` without the sensitive keys.
    pub public: Map<String, Value>,
    pub problems: Vec<OptionProblem>,
}

/// The manifest defaults with `layers` on top, lowest first.
///
/// A value that does not fit its option is an error problem naming the key
/// and the layer. It is skipped, so the rest applies and the key keeps what
/// lower layers gave it. A key the manifest does not declare is a warning
/// and is kept. A sensitive value is never quoted in a message.
pub fn merge(specs: &BTreeMap<String, OptionSpec>, layers: &[OptionLayer<'_>]) -> MergedOptions {
    let mut out = MergedOptions {
        all: defaults_of(specs),
        ..MergedOptions::default()
    };
    for layer in layers {
        apply_layer(specs, &mut out.all, layer, &mut out.problems);
    }
    out.public = public_of(specs, &out.all);
    out
}

/// The options with a default, before any layer.
pub fn defaults_of(specs: &BTreeMap<String, OptionSpec>) -> Map<String, Value> {
    specs
        .values()
        .filter_map(|spec| Some((spec.key.clone(), spec.default_value()?)))
        .collect()
}

/// Put one layer on top of `all`, the options so far. [`merge`] does it for
/// each enable layer, and the loader does it for the `opts` of each spec
/// fragment, which come after.
///
/// A plugin with no schema (`specs` is empty) takes the table as given,
/// merged key by key into what earlier layers set.
pub fn apply_layer(
    specs: &BTreeMap<String, OptionSpec>,
    all: &mut Map<String, Value>,
    layer: &OptionLayer<'_>,
    problems: &mut Vec<OptionProblem>,
) {
    let schemaless = specs.is_empty();
    for (key, value) in layer.opts {
        let problem = |message: String, error: bool, rejected: bool| OptionProblem {
            key: key.clone(),
            layer: layer.layer.to_string(),
            message,
            error,
            rejected,
        };
        let spec = specs.get(key);
        if let Some(spec) = spec
            && spec.sensitive
        {
            problems.push(problem(
                format!(
                    "option {key} ({}) is sensitive. Keep it out of config files: \
                     `rustbucket plugin secret set <plugin> {key}` stores it in the credential store",
                    layer.layer
                ),
                false,
                false,
            ));
        }
        if value.is_null() {
            all.remove(key);
            continue;
        }
        let Some(spec) = spec else {
            if !schemaless {
                problems.push(problem(
                    format!(
                        "option {key} ({}): the plugin declares no such option. Passed on to \
                         the plugin as given",
                        layer.layer
                    ),
                    false,
                    false,
                ));
            }
            let merged = match all.get(key) {
                Some(before) => deep_merge(before, value),
                None => value.clone(),
            };
            all.insert(key.clone(), merged);
            continue;
        };
        let candidate = match all.get(key) {
            Some(before) if spec.merges() => deep_merge(before, value),
            _ => value.clone(),
        };
        let mut findings = Vec::new();
        match spec.check_into(&candidate, key, &mut findings) {
            Ok(checked) => {
                all.insert(key.clone(), checked);
                for finding in findings {
                    problems.push(problem(
                        format!("option {} ({}): {}", key, layer.layer, finding.message),
                        finding.error,
                        false,
                    ));
                }
            }
            Err(reason) => {
                let got = if spec.sensitive {
                    String::new()
                } else {
                    format!(", got {}", shown_value(value))
                };
                problems.push(problem(
                    format!(
                        "option {key} ({}): {}{got}. Using {}",
                        layer.layer,
                        spec.shown(reason),
                        match all.get(key) {
                            Some(_) if spec.sensitive => "the earlier value".to_string(),
                            Some(kept) => shown_value(kept),
                            None => "no value".to_string(),
                        }
                    ),
                    true,
                    true,
                ));
            }
        }
    }
}

/// `all` without the sensitive keys and without the functions: what
/// `PluginInfo.opts` carries.
pub fn public_of(
    specs: &BTreeMap<String, OptionSpec>,
    all: &Map<String, Value>,
) -> Map<String, Value> {
    public_split(specs, all).0
}

/// [`public_of`] and the dotted paths of the functions it left out
/// (`templates.substitutions.date`, a list element as `[2]`).
pub fn public_split(
    specs: &BTreeMap<String, OptionSpec>,
    all: &Map<String, Value>,
) -> (Map<String, Value>, Vec<String>) {
    let mut paths = Vec::new();
    let public = all
        .iter()
        .filter(|(key, _)| !specs.get(*key).is_some_and(|spec| spec.sensitive))
        .filter_map(|(key, value)| {
            strip_fns(value, key, &mut paths).map(|value| (key.clone(), value))
        })
        .collect();
    (public, paths)
}

/// `value` without its functions. An object drops the key; a list keeps
/// the place with `null`.
fn strip_fns(value: &Value, path: &str, paths: &mut Vec<String>) -> Option<Value> {
    if is_fn(value) {
        paths.push(path.to_string());
        return None;
    }
    Some(match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter_map(|(key, inner)| {
                    strip_fns(inner, &format!("{path}.{key}"), paths).map(|v| (key.clone(), v))
                })
                .collect(),
        ),
        Value::Array(list) => Value::Array(
            list.iter()
                .enumerate()
                .map(|(at, inner)| {
                    strip_fns(inner, &format!("{path}[{}]", at + 1), paths).unwrap_or(Value::Null)
                })
                .collect(),
        ),
        other => other.clone(),
    })
}

/// `data` (the options without their functions, as the daemon reports them)
/// with the functions of `local` put back where `data` has no value at the
/// same place. A VM that takes the daemon's data keeps its own functions.
pub fn graft_fns(data: &mut Map<String, Value>, local: &Map<String, Value>) {
    fn walk(into: &mut Value, from: &Value) {
        match (into, from) {
            (Value::Object(into), Value::Object(from)) => {
                for (key, value) in from {
                    match into.get_mut(key) {
                        Some(slot) => walk(slot, value),
                        None if contains_fn(value) => {
                            into.insert(key.clone(), value.clone());
                        }
                        None => {}
                    }
                }
            }
            (Value::Array(into), Value::Array(from)) => {
                for (slot, value) in into.iter_mut().zip(from) {
                    if slot.is_null() && contains_fn(value) {
                        *slot = value.clone();
                    } else {
                        walk(slot, value);
                    }
                }
            }
            _ => {}
        }
    }
    for (key, value) in local {
        match data.get_mut(key) {
            Some(slot) => walk(slot, value),
            None if contains_fn(value) => {
                data.insert(key.clone(), value.clone());
            }
            None => {}
        }
    }
}

fn contains_fn(value: &Value) -> bool {
    is_fn(value)
        || match value {
            Value::Object(map) => map.values().any(contains_fn),
            Value::Array(list) => list.iter().any(contains_fn),
            _ => false,
        }
}

/// One UI surface's options file (`runtime/ui/options/<surface>.json`): the
/// file maps an option name to its spec, as a plugin manifest's `config`
/// table does, and the surface's option is the table of those fields. The
/// errors name `<surface>.<key>`, the shape of the option path they spoil.
pub fn surface_spec(surface: &str, text: &str) -> Result<OptionSpec, String> {
    if !valid_option_name(surface) {
        return Err(format!(
            "{surface}: a surface name is a lowercase letter, then lowercase letters, digits or `_`"
        ));
    }
    let file = serde_json::from_str::<Value>(text).map_err(|e| format!("{surface}.json: {e}"))?;
    let Some(fields) = file.as_object() else {
        return Err(format!(
            "{surface}.json: expected an object of option name to spec"
        ));
    };
    let mut errors = Vec::new();
    let mut parsed = BTreeMap::new();
    for (name, spec) in fields {
        if !valid_option_name(name) {
            return Err(format!("{surface}.json: invalid option name {name}"));
        }
        if let Some(spec) =
            OptionSpec::parse_nested(name, spec, &format!("{surface}.{name}"), &mut errors, false)
        {
            parsed.insert(name.clone(), spec);
        }
    }
    if !errors.is_empty() {
        return Err(format!("{surface}.json: {}", errors.join("; ")));
    }
    Ok(OptionSpec {
        key: surface.to_string(),
        ty: OptionType::Table(parsed),
        default: None,
        description: String::new(),
        editor: None,
        sensitive: false,
        min: None,
        max: None,
    })
}

/// The UI reads only the schema from the already approved plugin's local root.
/// It neither discovers plugins nor executes manifests.
pub fn manifest_specs(root: &crate::PluginRoot) -> Result<BTreeMap<String, OptionSpec>, String> {
    let Some(source) = root.read("plugin.json") else {
        return Ok(BTreeMap::new());
    };
    let manifest: Value = serde_json::from_str(&source).map_err(|e| e.to_string())?;
    let Some(config) = manifest.get("config") else {
        return Ok(BTreeMap::new());
    };
    let config = config
        .as_object()
        .ok_or("plugin config schema must be an object")?;
    let mut errors = Vec::new();
    let mut specs = BTreeMap::new();
    for (key, value) in config {
        if !crate::plugin_options::valid_option_name(key) {
            return Err(format!("invalid plugin option name {key}"));
        }
        if let Some(spec) = OptionSpec::parse(key, value, &format!("config.{key}"), &mut errors) {
            specs.insert(key.clone(), spec);
        }
    }
    if errors.is_empty() {
        Ok(specs)
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(value: Value) -> OptionSpec {
        let mut errors = Vec::new();
        let spec = OptionSpec::parse("opt", &value, "config.opt", &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        spec.expect("a spec")
    }

    fn spec_errors(value: Value) -> Vec<String> {
        let mut errors = Vec::new();
        OptionSpec::parse("opt", &value, "config.opt", &mut errors);
        errors
    }

    #[test]
    fn a_string_option_can_request_the_model_picker() {
        let model = spec(json!({"type":"string", "editor":"model"}));
        assert_eq!(model.editor, Some("model"));
        assert!(!spec_errors(json!({"type":"number", "editor":"model"})).is_empty());
        assert!(!spec_errors(json!({"type":"string", "editor":"unknown"})).is_empty());
    }

    fn specs() -> BTreeMap<String, OptionSpec> {
        let mut out = BTreeMap::new();
        for (key, value) in [
            (
                "backend",
                json!({ "type": "enum", "values": ["searxng", "brave"], "default": null }),
            ),
            (
                "max_results",
                json!({ "type": "integer", "default": 8, "min": 1, "max": 20 }),
            ),
            ("api_key", json!({ "type": "string", "sensitive": true })),
            ("tags", json!({ "type": "list", "default": [] })),
        ] {
            let mut errors = Vec::new();
            let parsed = OptionSpec::parse(key, &value, key, &mut errors).unwrap();
            out.insert(key.to_string(), parsed);
        }
        out
    }

    #[test]
    fn a_spec_checks_its_own_default_and_its_bounds() {
        assert!(
            spec_errors(json!({ "type": "integer", "default": 99, "max": 20 }))[0]
                .contains("above the maximum")
        );
        assert!(
            spec_errors(json!({ "type": "enum", "values": ["a"], "default": "b" }))[0]
                .contains("unknown value")
        );
        assert!(
            spec_errors(json!({ "type": "integer", "min": 5, "max": 1 }))[0]
                .contains("min is above max")
        );
        assert!(spec_errors(json!({ "type": "string", "min": 1 }))[0].contains("range"));
        assert!(spec_errors(json!({ "type": "enum" }))[0].contains("lists its values"));
        assert!(spec_errors(json!({ "type": "date" }))[0].contains("not one of"));
        assert!(spec_errors(json!({ "default": 1 }))[0].contains("type"));
        assert!(spec_errors(json!({ "type": "string", "colour": 1 }))[0].contains("unknown key"));
        assert!(spec_errors(json!({ "type": "list", "items": "date" }))[0].contains("not one of"));
    }

    #[test]
    fn check_option_takes_functions_anywhere_drops_unknown_keys_and_names_paths() {
        let spec = spec(json!({ "type": "table", "fields": {
            "frames": { "type": "list", "items": "string", "default": [] },
            "interval_ms": { "type": "integer", "default": 100, "min": 16, "max": 1000 },
            "make": { "type": "function" },
        }}));
        // A parked function stands wherever a value stands, an unknown key
        // drops with a warning, and missing fields keep their defaults.
        let mut warnings = Vec::new();
        let checked = spec
            .check_option(
                &json!({ "frames": "function:0", "typo": 1, "make": "function:3" }),
                "ui.spinner",
                &mut warnings,
            )
            .unwrap();
        assert_eq!(
            warnings,
            ["ui.spinner.typo: no such field, dropped".to_string()]
        );
        assert_eq!(checked["frames"], json!("function:0"));
        assert_eq!(checked["make"], json!("function:3"));
        assert_eq!(checked["interval_ms"], 100);
        assert!(checked.get("typo").is_none());
        // The option itself may be the function.
        assert!(
            spec.check_option(&json!("function:7"), "ui.spinner", &mut Vec::new())
                .is_ok()
        );
        // A marker is not a value in the plugin reading of the same spec.
        assert!(spec.check(&json!({ "frames": "function:0" })).is_err());
        // Errors name the value's path.
        for (value, path) in [
            (json!({ "interval_ms": "soon" }), "ui.spinner.interval_ms"),
            (json!({ "frames": ["a", 5] }), "ui.spinner.frames[2]"),
            (json!({ "frames": 5 }), "ui.spinner.frames"),
            (json!(5), "ui.spinner: expected a table"),
            (json!({ "interval_ms": 1 }), "ui.spinner.interval_ms"),
        ] {
            let error = spec
                .check_option(&value, "ui.spinner", &mut Vec::new())
                .unwrap_err();
            assert!(error.contains(path), "{value}: {error}");
        }
    }

    #[test]
    fn check_enforces_types_enums_ranges_and_list_items() {
        let max = spec(json!({ "type": "integer", "min": 1, "max": 20 }));
        assert_eq!(max.check(&json!(8)), Ok(json!(8)));
        assert_eq!(
            max.check(&json!(8.0)),
            Ok(json!(8)),
            "a whole float is an integer"
        );
        assert!(max.check(&json!(8.5)).is_err());
        assert!(max.check(&json!(0)).unwrap_err().contains("below"));
        assert!(max.check(&json!("8")).is_err());
        let number = spec(json!({ "type": "number", "max": 1 }));
        assert!(number.check(&json!(0.5)).is_ok());
        assert!(number.check(&json!(1.5)).is_err());
        let list = spec(json!({ "type": "list", "items": "integer" }));
        assert!(list.check(&json!([1, 2])).is_ok());
        assert!(list.check(&json!([1, "x"])).unwrap_err().contains("item 2"));
        assert!(spec(json!({ "type": "boolean" })).check(&json!(1)).is_err());
    }

    #[test]
    fn defaults_then_layers_lowest_first_and_null_clears() {
        let specs = specs();
        let user = json!({ "max_results": 12, "backend": "brave" });
        let project = json!({ "max_results": 3 });
        let cli = json!({ "backend": null });
        let merged = merge(
            &specs,
            &[
                OptionLayer {
                    layer: "user",
                    opts: user.as_object().unwrap(),
                },
                OptionLayer {
                    layer: "project",
                    opts: project.as_object().unwrap(),
                },
                OptionLayer {
                    layer: "command line",
                    opts: cli.as_object().unwrap(),
                },
            ],
        );
        assert_eq!(merged.all["max_results"], 3);
        assert!(
            !merged.all.contains_key("backend"),
            "null clears the option"
        );
        assert_eq!(merged.all["tags"], json!([]), "a default with no layer");
        assert!(merged.problems.is_empty(), "{:?}", merged.problems);
    }

    #[test]
    fn a_bad_value_names_the_key_and_layer_and_keeps_the_earlier_value() {
        let specs = specs();
        let user = json!({ "max_results": 12 });
        let project = json!({ "max_results": 99, "backend": "bing", "colour": "red" });
        let merged = merge(
            &specs,
            &[
                OptionLayer {
                    layer: "user",
                    opts: user.as_object().unwrap(),
                },
                OptionLayer {
                    layer: "project",
                    opts: project.as_object().unwrap(),
                },
            ],
        );
        assert_eq!(merged.all["max_results"], 12);
        assert!(!merged.all.contains_key("backend"));
        assert_eq!(merged.problems.len(), 3);
        let by_key = |key: &str| merged.problems.iter().find(|p| p.key == key).unwrap();
        assert_eq!(by_key("max_results").layer, "project");
        assert!(
            by_key("max_results")
                .message
                .contains("option max_results (project)")
        );
        assert!(by_key("max_results").message.contains("above the maximum"));
        assert!(by_key("backend").message.contains("\"bing\""));
        assert!(by_key("colour").message.contains("no such option"));
    }

    #[test]
    fn a_sensitive_value_is_kept_out_of_info_and_messages() {
        let specs = specs();
        let user = json!({ "api_key": "sk-secret-value" });
        let merged = merge(
            &specs,
            &[OptionLayer {
                layer: "user",
                opts: user.as_object().unwrap(),
            }],
        );
        assert_eq!(
            merged.all["api_key"], "sk-secret-value",
            "the plugin's own code gets it"
        );
        assert!(!merged.public.contains_key("api_key"), "info does not");
        assert_eq!(merged.problems.len(), 1);
        assert!(
            merged.problems[0]
                .message
                .contains("rustbucket plugin secret set")
        );
        assert!(!merged.problems[0].message.contains("sk-secret-value"));

        let wrong = json!({ "api_key": 7 });
        let merged = merge(
            &specs,
            &[OptionLayer {
                layer: "user",
                opts: wrong.as_object().unwrap(),
            }],
        );
        assert!(
            merged.problems.iter().all(|p| !p.message.contains('7')),
            "{:?}",
            merged.problems
        );
    }

    #[test]
    fn a_sensitive_enum_or_number_does_not_quote_its_value_in_a_reason() {
        let mut specs = BTreeMap::new();
        for (key, text) in [
            (
                "tier",
                json!({ "type": "enum", "values": ["free", "paid"], "sensitive": true }),
            ),
            (
                "pin",
                json!({ "type": "integer", "min": 1000, "max": 9999, "sensitive": true }),
            ),
            (
                "ratio",
                json!({ "type": "number", "max": 1, "sensitive": true }),
            ),
        ] {
            let mut errors = Vec::new();
            let spec = OptionSpec::parse(key, &text, key, &mut errors).expect("a spec");
            assert!(errors.is_empty(), "{errors:?}");
            specs.insert(key.to_string(), spec);
        }
        let user = json!({ "tier": "hunter2", "pin": 424242, "ratio": 87654.5 });
        let merged = merge(
            &specs,
            &[OptionLayer {
                layer: "user",
                opts: user.as_object().unwrap(),
            }],
        );
        // One "keep it out of config files" problem and one invalid value each.
        assert_eq!(merged.problems.len(), 6, "{:?}", merged.problems);
        for problem in &merged.problems {
            for secret in ["hunter2", "424242", "87654.5"] {
                assert!(!problem.message.contains(secret), "{}", problem.message);
            }
        }
        assert!(
            merged
                .problems
                .iter()
                .any(|p| p.message.contains("not a valid value"))
        );
    }

    #[test]
    fn a_sensitive_default_that_does_not_fit_is_not_quoted() {
        let mut errors = Vec::new();
        let value = json!({ "type": "enum", "values": ["a"], "sensitive": true, "default": "zzz" });
        assert!(OptionSpec::parse("k", &value, "config.k", &mut errors).is_none());
        assert_eq!(errors.len(), 1);
        assert!(!errors[0].contains("zzz"), "{errors:?}");
    }

    fn obsidian() -> BTreeMap<String, OptionSpec> {
        let mut out = BTreeMap::new();
        for (key, value) in [
            (
                "workspaces",
                json!({ "type": "list", "items": { "type": "table", "fields": {
                    "name": { "type": "string" },
                    "path": { "type": "string" },
                    "overrides": { "type": "any" },
                } } }),
            ),
            (
                "templates",
                json!({ "type": "table", "fields": {
                    "folder": { "type": "string", "default": "templates" },
                    "substitutions": { "type": "map", "values": "function" },
                    "nested": { "type": "table", "fields": {
                        "depth": { "type": "integer", "default": 2 },
                    } },
                } }),
            ),
            ("note_id_func", json!({ "type": "function" })),
            ("extra", json!({ "type": "any" })),
        ] {
            let mut errors = Vec::new();
            let parsed = OptionSpec::parse(key, &value, key, &mut errors).unwrap();
            assert!(errors.is_empty(), "{errors:?}");
            out.insert(key.to_string(), parsed);
        }
        out
    }

    fn layer<'a>(name: &'a str, value: &'a Value) -> OptionLayer<'a> {
        OptionLayer {
            layer: name,
            opts: value.as_object().unwrap(),
        }
    }

    #[test]
    fn new_types_parse_and_reject_misplaced_keys() {
        assert!(spec_errors(json!({ "type": "table" }))[0].contains("fields"));
        assert!(spec_errors(json!({ "type": "string", "fields": {} }))[0].contains("only a table"));
        assert!(
            spec_errors(json!({ "type": "function", "default": 1 }))[0].contains("no JSON default")
        );
        assert!(
            spec_errors(json!({ "type": "table", "fields": { "a": { "type": "date" } } }))[0]
                .contains("config.opt.fields.a.type")
        );
        assert!(
            spec_errors(json!({ "type": "table", "fields": {
                "a": { "type": "string", "sensitive": true } } }))[0]
                .contains("top-level")
        );
        let map = spec(json!({ "type": "map", "values": { "type": "integer", "max": 3 } }));
        assert!(map.check(&json!({ "a": 1, "b": 3 })).is_ok());
        assert!(map.check(&json!({ "a": 9 })).unwrap_err().contains("a:"));
        assert!(map.check(&json!([1])).is_err());
        assert_eq!(map.check(&json!([])), Ok(json!({})), "an empty Lua table");
        let any = spec(json!({ "type": "any" }));
        assert_eq!(
            any.check(&json!([1, { "a": null }])),
            Ok(json!([1, { "a": null }]))
        );
    }

    #[test]
    fn a_table_applies_defaults_recursively_and_a_list_checks_table_items() {
        let specs = obsidian();
        let layer_a = json!({ "templates": {}, "workspaces": [{ "name": "w", "path": "/p" }] });
        let merged = merge(&specs, &[layer("user", &layer_a)]);
        assert!(merged.problems.is_empty(), "{:?}", merged.problems);
        assert_eq!(
            merged.all["templates"],
            json!({ "folder": "templates", "nested": { "depth": 2 } })
        );
        assert_eq!(
            merged.all["workspaces"],
            json!([{ "name": "w", "path": "/p" }])
        );
        // The defaults are there with no layer at all.
        let merged = merge(&specs, &[]);
        assert_eq!(
            merged.all["templates"],
            json!({ "folder": "templates", "nested": { "depth": 2 } })
        );
        assert!(!merged.all.contains_key("workspaces"));
    }

    #[test]
    fn function_markers_satisfy_function_and_map_of_function() {
        let specs = obsidian();
        let marker = json!({ FN_KEY: "1" });
        let layer_a = json!({
            "note_id_func": marker,
            "templates": { "substitutions": { "date": { FN_KEY: "2" } } },
        });
        let merged = merge(&specs, &[layer("user", &layer_a)]);
        assert!(merged.problems.is_empty(), "{:?}", merged.problems);
        assert!(is_fn(&merged.all["note_id_func"]));
        let (public, paths) = public_split(&specs, &merged.all);
        assert!(!public.contains_key("note_id_func"));
        assert_eq!(
            public["templates"],
            json!({ "folder": "templates", "nested": { "depth": 2 }, "substitutions": {} })
        );
        assert_eq!(paths, ["note_id_func", "templates.substitutions.date"]);
        // Wrong: a string where a function goes.
        let bad = json!({ "note_id_func": "x" });
        let merged = merge(&specs, &[layer("user", &bad)]);
        assert_eq!(merged.problems.len(), 1);
        assert!(merged.problems[0].error && merged.problems[0].rejected);
        assert!(merged.problems[0].message.contains("expected a function"));
    }

    #[test]
    fn an_unknown_key_is_a_warning_and_is_kept() {
        let specs = obsidian();
        let layer_a = json!({
            "colour": { "a": 1 },
            "templates": { "folder": "t", "mystery": 5 },
        });
        let merged = merge(&specs, &[layer("init.lua:3", &layer_a)]);
        assert_eq!(merged.all["colour"], json!({ "a": 1 }));
        assert_eq!(merged.all["templates"]["mystery"], 5);
        assert_eq!(merged.problems.len(), 2, "{:?}", merged.problems);
        for problem in &merged.problems {
            assert!(!problem.error, "{problem:?}");
            assert_eq!(problem.layer, "init.lua:3");
        }
        assert!(
            merged
                .problems
                .iter()
                .any(|p| p.message.contains("option colour"))
        );
        assert!(
            merged
                .problems
                .iter()
                .any(|p| p.message.contains("templates.mystery"))
        );
    }

    #[test]
    fn a_wrong_nested_type_is_an_error_and_the_field_takes_its_default() {
        let specs = obsidian();
        let bad = json!({ "templates": { "folder": 7, "nested": { "depth": "deep" } },
                          "extra": 1 });
        let merged = merge(&specs, &[layer("user", &bad)]);
        assert_eq!(
            merged.all["templates"],
            json!({ "folder": "templates", "nested": { "depth": 2 } })
        );
        assert_eq!(merged.all["extra"], 1, "the rest applies");
        let errors: Vec<_> = merged.problems.iter().filter(|p| p.error).collect();
        assert_eq!(errors.len(), 2, "{:?}", merged.problems);
        assert!(errors.iter().all(|p| !p.rejected));
        assert!(
            errors
                .iter()
                .any(|p| p.message.contains("templates.folder"))
        );
        assert!(
            errors
                .iter()
                .any(|p| p.message.contains("templates.nested.depth"))
        );
        // A list item of the wrong type refuses the list; the key keeps its
        // earlier value.
        let good = json!({ "workspaces": [{ "name": "a" }] });
        let wrong = json!({ "workspaces": [5] });
        let merged = merge(&specs, &[layer("user", &good), layer("project", &wrong)]);
        assert_eq!(merged.all["workspaces"], json!([{ "name": "a" }]));
        let errors: Vec<_> = merged.problems.iter().filter(|p| p.error).collect();
        assert_eq!(errors.len(), 1, "{:?}", merged.problems);
        assert_eq!(errors[0].layer, "project");
        assert!(errors[0].rejected);
        assert!(errors[0].message.contains("item 1"));
        // A field of a table inside a list item falls back to its default.
        let wrong = json!({ "workspaces": [{ "name": 5, "path": "/p" }] });
        let merged = merge(&specs, &[layer("user", &wrong)]);
        assert_eq!(merged.all["workspaces"], json!([{ "path": "/p" }]));
        assert!(merged.problems[0].message.contains("workspaces[1].name"));
    }

    #[test]
    fn tables_merge_across_layers_and_lists_replace() {
        let specs = obsidian();
        let first = json!({ "templates": { "folder": "a", "substitutions": { "x": { FN_KEY: "1" } } },
                            "workspaces": [{ "name": "one" }, { "name": "two" }] });
        let second = json!({ "templates": { "substitutions": { "y": { FN_KEY: "2" } } },
                             "workspaces": [{ "name": "three" }] });
        let merged = merge(&specs, &[layer("user", &first), layer("project", &second)]);
        assert!(merged.problems.is_empty(), "{:?}", merged.problems);
        let templates = &merged.all["templates"];
        assert_eq!(templates["folder"], "a");
        assert!(is_fn(&templates["substitutions"]["x"]));
        assert!(is_fn(&templates["substitutions"]["y"]));
        assert_eq!(merged.all["workspaces"], json!([{ "name": "three" }]));
    }

    #[test]
    fn a_plugin_with_no_schema_gets_the_table_as_given() {
        let none = BTreeMap::new();
        let first =
            json!({ "a": { "b": { "c": 1 } }, "list": [1, { "x": 2 }], "f": { FN_KEY: "1" } });
        let second = json!({ "a": { "b": { "d": 2 } }, "z": null });
        let merged = merge(&none, &[layer("user", &first), layer("project", &second)]);
        assert!(merged.problems.is_empty(), "{:?}", merged.problems);
        assert_eq!(merged.all["a"], json!({ "b": { "c": 1, "d": 2 } }));
        assert_eq!(merged.all["list"], json!([1, { "x": 2 }]));
        assert!(is_fn(&merged.all["f"]));
    }

    #[test]
    fn graft_puts_this_vms_functions_back_into_the_daemons_data() {
        let local = json!({ "a": { "f": { FN_KEY: "1" }, "n": 1 }, "g": { FN_KEY: "2" },
                            "l": [{ FN_KEY: "3" }, 2] });
        let mut daemon = json!({ "a": { "n": 5 }, "l": [null, 2] })
            .as_object()
            .unwrap()
            .clone();
        graft_fns(&mut daemon, local.as_object().unwrap());
        assert_eq!(daemon["a"]["n"], 5, "the daemon's data stands");
        assert!(is_fn(&daemon["a"]["f"]));
        assert!(is_fn(&daemon["g"]));
        assert!(is_fn(&daemon["l"][0]));
    }

    #[test]
    fn a_bare_word_is_a_type_for_an_option_and_a_field() {
        let parsed = spec(json!("string"));
        assert_eq!(parsed.ty, OptionType::String);
        let table = spec(json!({ "type": "table", "fields": { "a": "integer", "b": "function" } }));
        let OptionType::Table(fields) = &table.ty else {
            panic!()
        };
        assert_eq!(fields["a"].ty, OptionType::Integer);
        assert_eq!(fields["b"].ty, OptionType::Function);
        assert!(spec_errors(json!("date"))[0].contains("not one of"));
    }

    #[test]
    fn a_nested_field_of_a_sensitive_table_never_quotes_its_value() {
        let text = json!({ "type": "table", "sensitive": true, "fields": {
            "tier": { "type": "enum", "values": ["free", "paid"] },
            "pin": { "type": "integer", "max": 9999 },
            "ids": { "type": "list", "items": "integer" },
            "inner": { "type": "table", "fields": { "k": "string" } },
        } });
        let spec = OptionSpec::parse("auth", &text, "auth", &mut Vec::new()).expect("a spec");
        let specs = BTreeMap::from([("auth".to_string(), spec)]);
        let user = json!({ "auth": { "tier": "hunter2", "pin": 424242,
                           "ids": ["s3cret"], "inner": { "k": 987654 } } });
        let merged = merge(
            &specs,
            &[OptionLayer {
                layer: "user",
                opts: user.as_object().unwrap(),
            }],
        );
        assert!(merged.problems.len() >= 4, "{:?}", merged.problems);
        for problem in &merged.problems {
            for secret in ["hunter2", "424242", "s3cret", "987654"] {
                assert!(!problem.message.contains(secret), "{}", problem.message);
            }
        }
    }

    #[test]
    fn graft_never_replaces_daemon_data_with_a_function() {
        let local = json!({ "l": [{ FN_KEY: "t:1" }, 2] });
        let mut daemon = json!({ "l": [1, 2] }).as_object().unwrap().clone();
        graft_fns(&mut daemon, local.as_object().unwrap());
        assert_eq!(daemon["l"], json!([1, 2]));
    }
}
