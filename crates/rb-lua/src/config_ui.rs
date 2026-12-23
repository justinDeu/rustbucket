//! Registration shared by every config host, including hosts not applying UI data.
use crate::config::ConfigCollector;
use rb_schema::config::*;
use rb_schema::config_ui::DictationOptions;

/// The UI surface option files under `runtime/ui/options/`, embedded at build
/// time: one file per surface, the file's name (without `.json`) the
/// surface's name. `build.rs` writes the table, so a new file registers a
/// new `rb.opt.ui.<surface>` with no Rust change.
static SURFACE_FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/surface_options.rs"));

fn name(value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err("UI identifier must not be empty".into())
    } else {
        Ok(())
    }
}

/// Register strict UI schemas. References to installed themes, layouts, actions,
/// panels and segments are checked by the UI after executable registrations.
/// Defaults are collection baselines only: consumers must apply the patch log.
pub fn register_ui_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register(
        "ui.theme",
        NamedOptions {
            name: "rustbucket".into(),
        },
        |v| name(&v.name),
    )?;
    collector.register(
        "ui.layout",
        NamedOptions {
            name: "default".into(),
        },
        |v| name(&v.name),
    )?;
    collector.register(
        "ui.timing",
        rb_schema::config_ui::UiTimingOptions::default(),
        rb_schema::config_ui::UiTimingOptions::validate,
    )?;
    collector.remove(
        "ui.timing.spinner_ms",
        "rb.opt.ui.timing.spinner_ms is removed: set rb.opt.ui.spinner.interval_ms",
    );
    collector.register(
        "ui.key_hints",
        rb_schema::config_ui::KeyHintsOptions::default(),
        rb_schema::config_ui::KeyHintsOptions::validate,
    )?;
    collector.register(
        "ui.kit",
        rb_schema::config_ui::KitOptions::default(),
        rb_schema::config_ui::KitOptions::validate,
    )?;
    collector.register(
        "ui.messages",
        rb_schema::config_ui::MessagesOptions::default(),
        rb_schema::config_ui::MessagesOptions::validate,
    )?;
    collector.register("ui.mouse", MouseOptions { enabled: true }, |_| Ok(()))?;
    collector.register("ui.transparent", false, |_| Ok(()))?;
    collector.register(
        "ui.panels",
        PanelOptions {
            default_hidden: vec![],
        },
        |v| {
            for id in &v.default_hidden {
                name(id)?;
            }
            Ok(())
        },
    )?;
    collector.register(
        "ui.keymaps",
        KeymapOptions {
            bindings: vec![],
            disabled: vec![],
            replace_all: false,
        },
        |v| {
            for b in &v.bindings {
                name(&b.mode)?;
                name(&b.key)?;
                name(&b.action)?;
                if let Some(context) = &b.context {
                    name(context)?;
                }
            }
            for b in &v.disabled {
                name(&b.mode)?;
                name(&b.key)?;
            }
            Ok(())
        },
    )?;
    collector.register(
        "ui.dictation",
        DictationOptions::default(),
        DictationOptions::validate,
    )?;
    collector.register(
        "ui.hooks",
        rb_schema::config_ui::HooksOptions::default(),
        rb_schema::config_ui::HooksOptions::validate,
    )?;
    // The surfaces the option files declare, after the typed options, so a
    // file that names one is an overlap error, not a shadow.
    for (surface, text) in SURFACE_FILES {
        let spec =
            crate::plugin_options::surface_spec(surface, text).map_err(|e| format!("ui: {e}"))?;
        collector
            .register_spec(&format!("ui.{surface}"), spec)
            .map_err(|e| format!("ui.{surface}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};

    fn collect(source: &str) -> mlua::Result<crate::config::CollectedConfig> {
        let mut c = ConfigCollector::default();
        register_ui_options(&mut c).unwrap();
        c.collect(
            &mlua::Lua::new(),
            source,
            ConfigOrigin {
                authority: ConfigAuthority::User,
                layer: "user".into(),
                source: "test".into(),
            },
        )
    }

    fn collect_on(lua: &mlua::Lua, source: &str) -> mlua::Result<crate::config::CollectedConfig> {
        let mut c = ConfigCollector::default();
        register_ui_options(&mut c).unwrap();
        c.collect(
            lua,
            source,
            ConfigOrigin {
                authority: ConfigAuthority::User,
                layer: "user".into(),
                source: "test".into(),
            },
        )
    }

    #[test]
    fn surface_option_files_are_discovered_and_the_table_is_the_disk() {
        // Discovery: the file under runtime/ui/options is registered, with
        // the defaults its spec declares.
        let mut c = ConfigCollector::default();
        register_ui_options(&mut c).unwrap();
        assert_eq!(
            c.defaults()["ui.spinner"],
            serde_json::json!({
                "frames": ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"],
                "interval_ms": 100,
            })
        );
        // The embedded table is the json files on disk, by surface name.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/ui/options");
        let mut disk: Vec<(String, String)> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
            .map(|entry| {
                (
                    entry
                        .path()
                        .file_stem()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    std::fs::read_to_string(entry.path()).unwrap(),
                )
            })
            .collect();
        disk.sort();
        let embedded: Vec<(String, String)> = SURFACE_FILES
            .iter()
            .map(|(surface, text)| (surface.to_string(), text.to_string()))
            .collect();
        assert_eq!(embedded, disk);
    }

    #[test]
    fn a_surface_option_takes_overrides_and_keeps_the_rest() {
        let collected = collect(
            r#"
            assert(#rb.opt.ui.spinner.frames == 10)
            assert(rb.opt.ui.spinner.interval_ms == 100)
            rb.opt.ui.spinner = { interval_ms = 60 }
            assert(rb.opt.ui.spinner.interval_ms == 60)
            assert(#rb.opt.ui.spinner.frames == 10)
            rb.opt.ui.spinner.frames = { 'a', 'b' }
            assert(rb.opt.ui.spinner.interval_ms == 60)
        "#,
        )
        .unwrap();
        assert_eq!(collected.effective["ui.spinner"]["interval_ms"], 60);
        assert_eq!(
            collected.effective["ui.spinner"]["frames"],
            serde_json::json!(["a", "b"])
        );
        assert_eq!(collected.patches.len(), 2);
    }

    #[test]
    fn a_function_value_is_kept_as_the_parked_function() {
        let lua = mlua::Lua::new();
        let collected = collect_on(
            &lua,
            r#"
            rb.opt.ui.spinner = { frames = function() return { 'x' } end }
            assert(type(rb.opt.ui.spinner.frames) == 'function')
        "#,
        )
        .unwrap();
        let marker = collected.effective["ui.spinner"]["frames"]
            .as_str()
            .expect("a marker string");
        assert!(marker.starts_with("function:"), "{marker}");
        let frames = crate::config::take_function(&lua, marker).expect("the parked function");
        assert_eq!(
            frames.call::<Vec<String>>(()).unwrap(),
            vec!["x".to_string()]
        );
    }

    #[test]
    fn an_unknown_key_is_a_warning_and_is_dropped() {
        let collected = collect("rb.opt.ui.spinner = { typo = 1, interval_ms = 50 }").unwrap();
        assert_eq!(
            collected
                .warnings
                .iter()
                .map(|w| w.message.as_str())
                .collect::<Vec<_>>(),
            ["ui.spinner.typo: no such field, dropped"]
        );
        assert_eq!(
            collected.warnings[0].origin.authority,
            ConfigAuthority::User
        );
        assert!(collected.effective["ui.spinner"].get("typo").is_none());
        assert_eq!(collected.effective["ui.spinner"]["interval_ms"], 50);
    }

    #[test]
    fn a_wrong_type_is_an_error_naming_the_path() {
        for (source, path) in [
            (
                "rb.opt.ui.spinner = { interval_ms = 'soon' }",
                "ui.spinner.interval_ms",
            ),
            ("rb.opt.ui.spinner = 5", "ui.spinner: expected a table"),
            (
                "rb.opt.ui.spinner = { frames = { 'a', 5 } }",
                "ui.spinner.frames[2]",
            ),
            ("rb.opt.ui.spinner = { frames = 5 }", "ui.spinner.frames"),
            (
                "rb.opt.ui.spinner = { interval_ms = 1 }",
                "ui.spinner.interval_ms",
            ),
        ] {
            let error = collect(source).err().unwrap().to_string();
            assert!(error.contains(path), "{source}: {error}");
        }
    }

    #[test]
    fn a_surface_file_may_not_name_a_typed_option() {
        let spec = crate::plugin_options::surface_spec(
            "theme",
            r#"{ "name": { "type": "string", "default": "dark" } }"#,
        )
        .unwrap();
        let mut c = ConfigCollector::default();
        register_ui_options(&mut c).unwrap();
        assert!(
            c.register_spec("ui.theme", spec)
                .unwrap_err()
                .contains("ui.theme"),
            "an overlap is a registration error"
        );
    }

    #[test]
    fn a_broken_surface_file_is_a_registration_error() {
        for (name, text) in [
            ("bad-type", r#"{ "a": { "type": "date" } }"#),
            ("not-json", "{"),
            ("a map, not specs", r#"{ "a": 1 }"#),
        ] {
            assert!(
                crate::plugin_options::surface_spec(name, text).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn timing_takes_values_in_range_and_keeps_the_rest() {
        let c = collect("rb.opt.ui.timing = { redraw_pace_ms = 16, cursor_blink_ms = 0 }").unwrap();
        let timing = &c.effective["ui.timing"];
        assert_eq!(timing["smooth_streaming"], true);
        assert_eq!(timing["redraw_pace_ms"], 16);
        assert_eq!(timing["cursor_blink_ms"], 0);
        assert_eq!(timing["approval_quiet_ms"], 400);
        assert_eq!(timing["cancel_double_press_ms"], 2000);
    }

    #[test]
    fn the_spinner_pace_moved_to_the_spinner_surface() {
        // The whole-table form names the field it refuses; the direct form
        // names what replaced it.
        let table = collect("rb.opt.ui.timing = { spinner_ms = 200 }")
            .err()
            .unwrap();
        assert!(table.to_string().contains("spinner_ms"), "{table}");
        let direct = collect("rb.opt.ui.timing.spinner_ms = 200").err().unwrap();
        assert!(
            direct.to_string().contains("rb.opt.ui.spinner.interval_ms"),
            "{direct}"
        );
    }

    #[test]
    fn timing_outside_its_range_is_rejected_with_the_field_named() {
        for (source, field) in [
            ("{ redraw_pace_ms = 0 }", "redraw_pace_ms"),
            ("{ redraw_pace_ms = 1001 }", "redraw_pace_ms"),
            ("{ cursor_blink_ms = 50 }", "cursor_blink_ms"),
            ("{ cursor_blink_ms = 5001 }", "cursor_blink_ms"),
            ("{ approval_quiet_ms = 0 }", "approval_quiet_ms"),
            ("{ approval_quiet_ms = 399 }", "approval_quiet_ms"),
            ("{ cancel_double_press_ms = 100 }", "cancel_double_press_ms"),
            (
                "{ cancel_double_press_ms = 10001 }",
                "cancel_double_press_ms",
            ),
        ] {
            let err = collect(&format!("rb.opt.ui.timing = {source}"))
                .err()
                .unwrap();
            assert!(err.to_string().contains(field), "{source}: {err}");
        }
        for source in [
            "{ spinner_ms = -1 }",
            "{ spinner_ms = '100' }",
            "{ spinner_ms = 100.5 }",
            "{ typo = 1 }",
            "false",
        ] {
            assert!(
                collect(&format!("rb.opt.ui.timing = {source}")).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn typed_ui_domains_still_refuse_a_function() {
        // A function parks as a `function:<n>` marker only where a spec or
        // the permissions predicates take one. In a typed ui schema the
        // marker is a string, which could sneak past a string field, so the
        // schema keeps refusing a function outright. `ui.input` and
        // `ui.statusline` are not typed anymore: their files take functions,
        // like every surface's.
        for source in [
            "rb.opt.ui.mouse = { enabled = function() end }",
            "rb.opt.ui.hooks = { budget_row_ms = function() end }",
        ] {
            assert!(
                collect(source).is_err(),
                "a function has no place in a typed ui domain: {source}"
            );
        }
    }

    #[test]
    fn all_ui_objects_are_strict_and_nested_dictation_is_validated() {
        for source in [
            "rb.opt.ui.mouse = { enabled = 'yes' }",
            "rb.opt.ui.transparent = 'yes'",
            "rb.opt.ui.transparent = { enabled = true }",
            "rb.opt.ui.theme = { typo = 'dark' }",
            "rb.opt.ui.dictation = { stt = { api = { secret = 'no' } } }",
            "rb.opt.ui.dictation = { capture = { sample_rate = 0 } }",
            "rb.opt.ui.dictation = { refine = { engine = 'typo' } }",
            "rb.opt.ui.messages = { history = 'lots' }",
            "rb.opt.ui.messages = { routes = { { filter = { level = 'loud' } } } }",
            "rb.opt.ui.messages = { routes = { { typo = true } } }",
        ] {
            let mut c = ConfigCollector::default();
            register_ui_options(&mut c).unwrap();
            assert!(
                c.collect(
                    &mlua::Lua::new(),
                    source,
                    ConfigOrigin {
                        authority: ConfigAuthority::User,
                        layer: "user".into(),
                        source: "test".into(),
                    },
                )
                .is_err(),
                "{source}"
            );
        }
    }
}
