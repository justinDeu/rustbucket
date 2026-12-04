//! Pure extension configuration contracts shared by the engine and UI.
//! Registry membership and grants remain the owning host's responsibility.
use crate::config::ConfigCollector;
use rb_schema::auto_review::AutoReviewConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionOptions {
    /// Whether the permissions runtime component loads. Off, a session
    /// asks before every action (the built-in fallback mode).
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub default_mode: Option<String>,
    pub modes: BTreeMap<String, PermissionModeOptions>,
    /// Names of files and directories whose writes an Auto session sends
    /// to the owner. Assigned in the user's files it replaces the list; a
    /// project or plugin can only add names.
    pub protected: Vec<String>,
    /// Path globs a file tool may not read without the owner's answer,
    /// wherever the session's roots reach. Layered like `protected`: the
    /// user's assignment replaces the shipped defaults, a project's or
    /// plugin's only adds to them.
    pub read_deny: Vec<String>,
}

impl Default for PermissionOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            default_mode: None,
            modes: BTreeMap::new(),
            protected: rb_schema::config_permissions::default_protected(),
            read_deny: rb_schema::config_permissions::default_read_deny(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionModeOptions {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "reviewer")]
    pub reviewer: Option<AutoReviewConfig>,
    /// Tier-0 classes of the mode, each mapped to its rule: `false` drops
    /// the rule, `true` adds it where it is not a default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<ModeAllow>,
    /// A function called once per call no rule settled. Held as the marker
    /// `function:<n>` the option setter parks the function under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decide: Option<String>,
}

/// The classes a mode's tier 0 allows.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModeAllow {
    pub read_only_shell: Option<bool>,
    /// `true` or `false`, or the list of programs that replaces the set.
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "dev_shell"
    )]
    pub dev_shell: Option<DevShell>,
    pub workspace_write: Option<bool>,
    pub read_anywhere: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DevShell {
    Switch(bool),
    Programs(Vec<String>),
}

fn dev_shell<'de, D>(deserializer: D) -> Result<Option<DevShell>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut value = serde_json::Value::deserialize(deserializer)?;
    // Lua's empty table is ambiguous; here the concrete schema says list.
    if value.as_object().is_some_and(|object| object.is_empty()) {
        value = serde_json::Value::Array(Vec::new());
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn reviewer<'de, D>(deserializer: D) -> Result<Option<AutoReviewConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut value = serde_json::Value::deserialize(deserializer)?;
    // Lua's empty table is ambiguous; here the concrete schema says list.
    if let Some(entries) = value.get_mut("trusted_environment")
        && entries.as_object().is_some_and(|object| object.is_empty())
    {
        *entries = serde_json::Value::Array(Vec::new());
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl PermissionOptions {
    pub fn validate(&self) -> Result<(), String> {
        if self
            .default_mode
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
            || self.modes.keys().any(|name| name.trim().is_empty())
        {
            return Err("permission mode names must not be empty".into());
        }
        rb_schema::config_permissions::check_protected(&self.protected)?;
        rb_schema::config_permissions::check_read_deny(&self.read_deny)?;
        for (name, mode) in &self.modes {
            if mode
                .decide
                .as_ref()
                .is_some_and(|marker| !marker.starts_with("function:"))
            {
                return Err(format!("modes.{name}.decide must be a function"));
            }
            if let Some(reviewer) = &mode.reviewer {
                reviewer
                    .validate()
                    .map_err(|e| format!("modes.{name}.reviewer: {e}"))?;
            }
        }
        Ok(())
    }
}

pub fn register_permission_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register(
        "permissions",
        PermissionOptions::default(),
        PermissionOptions::validate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};

    #[test]
    fn permissions_contract_is_typed_and_reuses_reviewer_limits() {
        for (source, valid) in [
            (
                "rb.opt.permissions = {default_mode='auto', modes={auto={reviewer={timeout_ms=1000}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={max_output_tokens=1}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={typo=true}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={default='allow'}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={allow={dev_shell=true, workspace_write=false}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={allow={dev_shell={'cargo','just'}}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={allow={dev_shel=true}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={allow={read_anywhere='yes'}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={decide=function() end}}}",
                true,
            ),
            ("rb.opt.permissions = {modes={auto={decide='ask'}}}", false),
            (
                "rb.opt.permissions = {protected={'.git-crypt','x.lock'}}",
                true,
            ),
            ("rb.opt.permissions = {protected={}}", true),
            ("rb.opt.permissions = {protected={'a/b'}}", false),
            ("rb.opt.permissions = {protected={''}}", false),
            ("rb.opt.permissions = {protected='x'}", false),
            ("rb.opt.permissions = {default_mode=42}", false),
            ("rb.opt.permissions = {default_mode=rb.json.null}", false),
            (
                "rb.opt.permissions = {modes={auto={reviewer=rb.json.null}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={trusted_environment={}}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={effort='off'}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={effort='medium'}}}}",
                true,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={effort='typo'}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={effort='xhigh'}}}}",
                false,
            ),
            (
                "rb.opt.permissions = {modes={auto={reviewer={effort=4}}}}",
                false,
            ),
        ] {
            let mut collector = ConfigCollector::default();
            register_permission_options(&mut collector).unwrap();
            let result = collector.collect(
                &mlua::Lua::new(),
                source,
                ConfigOrigin {
                    authority: ConfigAuthority::User,
                    layer: "user".into(),
                    source: "test".into(),
                },
            );
            assert_eq!(result.is_ok(), valid, "{source}");
        }
    }
}
