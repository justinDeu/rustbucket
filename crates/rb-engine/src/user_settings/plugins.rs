//! The user layer of the plugin spec. Project and per-run plugins are
//! visible, but a session cannot make their code load globally.
use super::*;
use rb_lua::plugin_options::OptionType;
use rb_schema::plugin::PluginOrigin;
use serde_json::json;

fn editable(origin: &PluginOrigin) -> bool {
    matches!(
        origin,
        PluginOrigin::Bundled | PluginOrigin::Installed { .. } | PluginOrigin::User
    )
}

fn scalar(ty: &OptionType) -> Option<&'static str> {
    match ty {
        OptionType::String | OptionType::Enum(_) => Some("string"),
        OptionType::Boolean => Some("boolean"),
        OptionType::Number | OptionType::Integer => Some("number"),
        _ => None,
    }
}

pub(super) fn catalog(
    runtime: &SessionRuntime,
    saved: &Value,
    changed: Option<&SettingChange>,
) -> SettingField {
    // A successful save can replace the caller's UI. Echo the primary
    // changed path so it can reopen the corresponding plugin and option.
    let changed = changed.map(|change| change.path.as_str());
    let changed_name = changed
        .and_then(|path| path.strip_prefix("plugins."))
        .and_then(|suffix| suffix.split('.').next());
    let mut plugins = Vec::new();
    for plugin in &runtime.plugins.set.plugins {
        let info = &plugin.info;
        if info.origin.is_runtime() {
            continue;
        }
        let patch = &saved[file::PLUGINS][&info.name];
        let can_edit = editable(&info.origin) && plugin.manifest.is_some();
        let mut fields = Vec::new();
        if let Some(manifest) = &plugin.manifest {
            for (key, spec) in &manifest.config {
                if spec.sensitive {
                    continue;
                }
                let Some(kind) = scalar(&spec.ty) else {
                    continue;
                };
                let choices = if let OptionType::Enum(options) = &spec.ty {
                    Some(options)
                } else {
                    None
                };
                fields.push(json!({
                    "key": key, "kind": kind, "description": spec.description, "editor": spec.editor,
                    "value": info.opts.get(key).or(spec.default.as_ref()),
                    "saved": patch["opts"].get(key), "choices": choices,
                }));
            }
        }
        plugins.push(json!({
            "name": info.name, "version": info.version, "description": info.description,
            "changed": changed.filter(|_| changed_name == Some(info.name.as_str())),
            "origin": info.origin, "editable": can_edit, "enabled": info.enabled,
            "reason": info.disabled_reason, "saved": patch.get("enabled"),
            "options": fields, "configured": patch.is_object(),
        }));
    }
    SettingField {
        path: file::PLUGINS.into(),
        value: Some(Value::Array(plugins)),
        saved: None,
        sources: vec![],
        choices: vec![],
    }
}

pub(super) fn validate(
    runtime: &SessionRuntime,
    path: &str,
    value: Option<&Value>,
) -> Result<(), String> {
    let (name, field) = path.split_once('.').unwrap_or((path, ""));
    let plugin = runtime
        .plugins
        .set
        .get(name)
        .ok_or_else(|| format!("Unknown plugin {name}"))?;
    if !editable(&plugin.info.origin) {
        return Err(format!("{name} is not a user plugin"));
    }
    if field.is_empty() && value.is_none() {
        return Ok(());
    }
    let manifest = plugin
        .manifest
        .as_ref()
        .ok_or_else(|| format!("Cannot load {name}'s manifest"))?;
    if field == "enabled" && value.is_none_or(Value::is_boolean) {
        return Ok(());
    }
    let Some(spec) = field
        .strip_prefix("opts.")
        .and_then(|key| manifest.config.get(key))
        .filter(|spec| !spec.sensitive && scalar(&spec.ty).is_some())
    else {
        return Err(format!("Cannot edit {path}"));
    };
    if let Some(value) = value {
        spec.check(value).map_err(|e| format!("{path} — {e}"))?;
    }
    Ok(())
}
