//! The user's `settings.json` as a layer of `rb.opt` (`rb_schema::settings`
//! has the file's shape). Both loaders run it right after the user's
//! `init.lua`: each value is assigned as the user's, with the source
//! `settings.json`, so it wins over what `init.lua` set and a project's
//! files still apply after it.

use std::path::{Path, PathBuf};

use rb_schema::config::{ConfigAuthority, ConfigOrigin};
use rb_schema::settings::{self, OPT, SOURCE};
use serde_json::Value;

use crate::config::LiveOptions;

/// Where the file is in `config_dir`.
pub fn path(config_dir: &Path) -> PathBuf {
    config_dir.join(settings::FILE)
}

/// The file in `config_dir` as JSON: an empty object when there is none. A
/// file that does not read or holds no JSON object is an error that names it.
pub fn read(config_dir: &Path) -> Result<Value, String> {
    let path = path(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Value::Object(Default::default()));
        }
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(_) => Err(format!("{}: not a JSON object", path.display())),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Apply only data, never imports, paths, keys or callbacks from settings.
/// Let the normal spec merger and manifest validation handle precedence.
pub fn apply_plugins(lua: &mlua::Lua, file: &Value) -> mlua::Result<()> {
    use crate::plugin_spec::{SpecApi, SpecLayer};
    let Some(plugins) = file.get(settings::PLUGINS) else {
        return Ok(());
    };
    let plugins = plugins
        .as_object()
        .ok_or_else(|| mlua::Error::runtime("plugins must be an object"))?;
    let entries = lua.create_table()?;
    for (name, patch) in plugins {
        let entry = lua.create_table()?;
        entry.set(1, name.as_str())?;
        if let Some(enabled) = patch.get("enabled") {
            entry.set(
                "enabled",
                enabled.as_bool().ok_or_else(|| {
                    mlua::Error::runtime(format!("{name}.enabled must be boolean"))
                })?,
            )?;
        }
        if let Some(opts) = patch.get("opts") {
            if !opts.is_object() {
                return Err(mlua::Error::runtime(format!(
                    "{name}.opts must be an object"
                )));
            }
            entry.set("opts", crate::json::to_lua_plain(lua, opts)?)?;
        }
        if patch.get("enabled").is_some() || patch.get("opts").is_some() {
            entries.push(entry)?;
        }
    }
    SpecApi::of(lua).record(lua, SpecLayer::User, mlua::Value::Table(entries), SOURCE)
}

/// The origin of a value the file sets: the user's.
pub fn origin() -> ConfigOrigin {
    ConfigOrigin {
        authority: ConfigAuthority::User,
        layer: "user".into(),
        source: SOURCE.into(),
    }
}

/// Whether a patch's source is the file.
pub fn is_settings(origin: &ConfigOrigin) -> bool {
    origin.source == SOURCE
}

/// A value of the file that hides a different one the user's files set.
#[derive(Clone, Debug, PartialEq)]
pub struct Hidden {
    /// The dotted `rb.opt` path.
    pub path: String,
    /// What the file sets, in effect now.
    pub value: Value,
    /// What the user's file set there.
    pub hidden: Value,
    /// The `file:line` that set it.
    pub source: String,
}

/// What applying the file did.
#[derive(Debug, Default)]
pub struct Applied {
    /// A value the VM refused, as `rb.opt.<path>: <why>`. The rest applied.
    pub errors: Vec<String>,
    /// The values that hide one the user's files set.
    pub hidden: Vec<Hidden>,
}

/// Apply the `opt` section of `file` to `live`, one leaf at a time, after
/// the user's files ran. A path this VM registers no option for is the other
/// VM's and is left alone.
pub fn apply(live: &LiveOptions, file: &Value) -> Applied {
    let mut applied = Applied::default();
    let Some(opt) = file.get(OPT) else {
        return applied;
    };
    let before = live.history();
    for (path, value) in settings::leaves(opt) {
        if !live.holds(&path) {
            continue;
        }
        if let Err(error) = live.assign(&path, value.clone(), origin()) {
            applied.errors.push(format!("rb.opt.{path}: {error}"));
            continue;
        }
        let set_before = before.iter().rev().find_map(|patch| {
            (patch.origin.authority == ConfigAuthority::User && !is_settings(&patch.origin))
                .then(|| settings::patch_value_at(&patch.path, &patch.value, &path))
                .flatten()
                .map(|hidden| (hidden, &patch.origin.source))
        });
        if let Some((hidden, source)) = set_before
            && hidden != value
        {
            applied.hidden.push(Hidden {
                path,
                value: value.clone(),
                hidden: hidden.clone(),
                source: source.clone(),
            });
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribution::{Owner, Root};
    use crate::config::ConfigCollector;
    use serde_json::json;

    #[derive(Clone, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Themes {
        default: String,
        dim: bool,
    }

    fn vm() -> (crate::Vm, LiveOptions) {
        let vm = crate::Vm::new(crate::VmOptions::default()).unwrap();
        crate::base::install(vm.lua()).unwrap();
        let mut c = ConfigCollector::default();
        c.register(
            "themes",
            Themes {
                default: "dusk".into(),
                dim: false,
            },
            |_| Ok(()),
        )
        .unwrap();
        let live = c.install(vm.lua()).unwrap();
        live.set_open(true);
        (vm, live)
    }

    fn run(vm: &crate::Vm, source: &str) {
        vm.with_root(Root::new(Owner::User, "init.lua"), || {
            vm.run_chunk("init.lua", source, std::time::Duration::from_secs(5))
        })
        .unwrap();
    }

    #[test]
    fn the_file_wins_over_init_lua_and_names_what_it_hides() {
        let (vm, live) = vm();
        run(&vm, "rb.opt.themes = { default = 'dusk', dim = true }");
        let applied = apply(
            &live,
            &json!({ "opt": { "themes": { "default": "nord", "dim": true }, "ui": { "x": 1 } } }),
        );
        assert!(applied.errors.is_empty(), "{:?}", applied.errors);
        assert_eq!(live.option("themes").unwrap()["default"], "nord");
        // `dim` is the same value, and `ui.x` is another VM's option.
        assert_eq!(
            applied.hidden,
            vec![Hidden {
                path: "themes.default".into(),
                value: json!("nord"),
                hidden: json!("dusk"),
                source: "init.lua:1".into(),
            }]
        );
        let history = live.history();
        assert_eq!(history.last().unwrap().origin, origin());
    }

    #[test]
    fn a_refused_value_costs_only_itself() {
        let (_vm, live) = vm();
        let applied = apply(
            &live,
            &json!({ "opt": { "themes": { "default": 3, "dim": true } } }),
        );
        assert_eq!(applied.errors.len(), 1, "{:?}", applied.errors);
        assert!(applied.errors[0].starts_with("rb.opt.themes.default: "));
        assert_eq!(live.option("themes").unwrap()["dim"], true);
        assert!(apply(&live, &json!({})).errors.is_empty());
    }

    #[test]
    fn a_loaded_vm_checks_a_value_without_taking_it() {
        let (vm, live) = vm();
        run(&vm, "rb.opt.themes = { default = 'dusk' }");
        live.set_open(false);
        let patches = live.history().len();
        assert!(
            live.check("themes.default", json!("nord"), origin())
                .is_ok()
        );
        assert!(live.check("themes.default", json!(3), origin()).is_err());
        assert!(live.check("themes.nope", json!(1), origin()).is_err());
        assert!(live.check("missing", json!(1), origin()).is_err());
        assert_eq!(live.value("themes.default"), Some(json!("dusk")));
        assert_eq!(live.value("missing.x"), None);
        assert_eq!(live.history().len(), patches, "a check records nothing");
    }

    #[test]
    fn read_takes_a_missing_file_as_empty_and_names_a_bad_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()).unwrap(), json!({}));
        std::fs::write(path(dir.path()), "[1]").unwrap();
        assert!(read(dir.path()).unwrap_err().contains("not a JSON object"));
        std::fs::write(path(dir.path()), "{").unwrap();
        assert!(read(dir.path()).unwrap_err().contains("settings.json"));
    }
}
