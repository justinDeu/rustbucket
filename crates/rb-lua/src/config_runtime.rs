//! The options of the runtime: the harness's own Lua under `runtime/`, which
//! always loads and is never named in a spec. Each component's options are
//! typed and live at `rb.opt.<name>` (a name with `-` takes `_`), with
//! `enabled` to turn it off. The ui component's options sit directly under
//! `rb.opt.ui`, beside the UI's own (`rb.opt.ui.theme` and the rest), as
//! scalar options: `rb.opt.ui.enabled`, `rb.opt.ui.group_agent_calls`.
//!
//! Every VM registers them, so a file reads the same in each. The loaders
//! read the values once the init files ran: `enabled` decides whether the
//! component loads, and the rest are the options its code gets, as a
//! plugin's `opts`.
use crate::config::ConfigCollector;
use rb_schema::config::ConfigAuthority;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;

/// One runtime component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component {
    /// Its name, as `runtime/<name>/` and `plugin.json` have it.
    pub name: &'static str,
    /// Where its options are under `rb.opt`.
    pub path: &'static str,
}

/// The components this build has, in no particular order.
pub const COMPONENTS: &[Component] = &[
    Component {
        name: "agents",
        path: "agents",
    },
    Component {
        name: "export",
        path: "export",
    },
    Component {
        name: "format",
        path: "format",
    },
    Component {
        name: "goal",
        path: "goal",
    },
    Component {
        name: "health",
        path: "health",
    },
    // The UI's component library. It has no switch: /health and /status
    // and plugins' windows are built on it. Its look is `rb.opt.ui.kit`.
    Component {
        name: "kit",
        path: "kit",
    },
    // The message layer over rb.ui.notify: emit, route, history. Its routes
    // and ring are `rb.opt.ui.messages`, beside the UI's own options.
    Component {
        name: "msg",
        path: "msg",
    },
    Component {
        name: "permissions",
        path: "permissions",
    },
    Component {
        name: "prompt",
        path: "prompt",
    },
    Component {
        name: "providers",
        path: "providers",
    },
    Component {
        name: "reminders",
        path: "reminders",
    },
    // Skills about rustbucket itself, read from the binary. No Lua.
    Component {
        name: "rustbucket",
        path: "rustbucket",
    },
    Component {
        name: "selfdev",
        path: "selfdev",
    },
    Component {
        name: "teams-ui",
        path: "teams_ui",
    },
    Component {
        name: "themes",
        path: "themes",
    },
    Component {
        name: "todo",
        path: "todo",
    },
    Component {
        name: "ui",
        path: "ui",
    },
    // Daemon swaps and updates in the UI: the parked selfdev_reload block,
    // the status segments, the notices.
    Component {
        name: "update-ui",
        path: "update_ui",
    },
    Component {
        name: "usage-status",
        path: "usage_status",
    },
    // Helpers for the runtime and for plugins. It has no options and no
    // switch: the other components load through it.
    Component {
        name: "util",
        path: "util",
    },
];

/// The component named `name`, when the runtime has one.
pub fn component(name: &str) -> Option<&'static Component> {
    COMPONENTS.iter().find(|c| c.name == name)
}

/// The error of a spec entry that names a runtime component.
pub fn named_in_spec(component: &Component) -> String {
    format!(
        "{} is part of the runtime: set rb.opt.{}.enabled = false",
        component.name, component.path
    )
}

/// Whether option `key` of `component` is read only by the UI VM. The UI
/// VM's own value of such an option stands, whatever the daemon's set says:
/// `if rb.vm.kind == "ui" then rb.opt.ui.approval = { compact = true } end`
/// works.
pub fn ui_only(component: &Component, key: &str) -> bool {
    match component.name {
        "ui" | "themes" | "usage-status" | "teams-ui" | "update-ui" => true,
        "goal" | "todo" => key == "segment" || key == "panel",
        _ => false,
    }
}

/// The name the ui component had as a plugin.
pub const OLD_UI: &str = "ui-default";

/// The error of a spec entry that names the old ui plugin.
pub fn old_ui_in_spec() -> String {
    format!("{OLD_UI} is the runtime's ui: configure it with rb.opt.ui")
}

fn yes() -> bool {
    true
}

/// A component with no options of its own besides `enabled`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Toggle {
    pub enabled: bool,
}

impl Default for Toggle {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// When an active goal should prompt the model again.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalMode {
    Periodic,
    Idle,
}

/// `rb.opt.goal`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GoalOptions {
    pub enabled: bool,
    pub mode: GoalMode,
    pub remind_every: u32,
    pub panel: bool,
    pub segment: bool,
}

impl Default for GoalOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: GoalMode::Idle,
            remind_every: 8,
            panel: true,
            segment: false,
        }
    }
}

/// `rb.opt.todo`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TodoOptions {
    pub enabled: bool,
    /// Register `todo_write`. Off leaves the rest of the component idle.
    pub tool: bool,
    /// Remind the model of open items after this many turns without an
    /// update. 0 turns the nudge off.
    pub nudge_after_turns: u32,
    /// Add the todo segment to the default statusline.
    pub segment: bool,
    /// Draw the checklist above the input in the default layout.
    pub panel: bool,
}

impl Default for TodoOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            tool: true,
            nudge_after_turns: 0,
            segment: false,
            panel: true,
        }
    }
}

impl TodoOptions {
    pub fn validate(&self) -> Result<(), String> {
        range(
            "todo.nudge_after_turns",
            self.nudge_after_turns.into(),
            0,
            1000,
        )
    }
}

/// `rb.opt.reminders`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemindersOptions {
    pub enabled: bool,
    /// Tell the model when the local date moved on since the session started.
    pub date: bool,
    /// Tell the model when the permission mode changes.
    pub mode: bool,
    /// Tell the model when the model or the reasoning effort changes.
    pub model: bool,
    /// Tell the model when a file it read or wrote changed on disk since.
    pub files: bool,
    /// Give the model the AGENTS.md or CLAUDE.md of a subdirectory when it
    /// first reads or edits a file there.
    pub nested: bool,
    /// Most changed-file notes in one request.
    pub files_max: u32,
    /// Most bytes of one instruction file in a note.
    pub nested_max_bytes: u32,
}

impl Default for RemindersOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            date: true,
            mode: true,
            model: true,
            files: true,
            nested: true,
            files_max: 5,
            nested_max_bytes: 8192,
        }
    }
}

impl RemindersOptions {
    pub fn validate(&self) -> Result<(), String> {
        range("reminders.files_max", self.files_max.into(), 1, 50)?;
        range(
            "reminders.nested_max_bytes",
            self.nested_max_bytes.into(),
            256,
            65536,
        )
    }
}

/// One formatter of `rb.opt.format.formatters`. A field left out keeps the
/// built-in definition of the same name, so `{ args = { "--check" } }` changes
/// only the arguments.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FormatterOptions {
    /// The program, found on `PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Its arguments. `$FILENAME`, `$DIRNAME`, `$RELATIVE_FILEPATH` and
    /// `$EXTENSION` stand for the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Send the file on standard input and take the result from standard
    /// output. Off: the program rewrites the file named by its arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<bool>,
    /// The exit codes that count as success. Default `{ 0 }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_codes: Option<Vec<i32>>,
    /// Kill the program after this many milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
    /// The directory the program runs in: `file` (the file's own) or
    /// `project` (the session's working directory).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<FormatterCwd>,
    /// Environment variables added for the program.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

/// Where a formatter runs.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FormatterCwd {
    File,
    Project,
}

/// `rb.opt.format`. Off until `format_after_edit` or `/format` is used.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FormatOptions {
    pub enabled: bool,
    /// Format a file after the model's edit or write tool changed it.
    pub format_after_edit: bool,
    /// The formatters to run for a file type, in order. Names of the
    /// built-in formatters or of `formatters`.
    pub formatters_by_ft: BTreeMap<String, Vec<String>>,
    /// Definitions that add to or change the built-in ones.
    pub formatters: BTreeMap<String, FormatterOptions>,
    /// Longest a file may be, in bytes, to be formatted.
    pub max_bytes: u32,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            format_after_edit: false,
            formatters_by_ft: BTreeMap::new(),
            formatters: BTreeMap::new(),
            max_bytes: 1_048_576,
        }
    }
}

impl FormatOptions {
    pub fn validate(&self) -> Result<(), String> {
        range("format.max_bytes", self.max_bytes.into(), 1, 67_108_864)?;
        for (filetype, names) in &self.formatters_by_ft {
            if filetype.trim().is_empty() {
                return Err("format.formatters_by_ft: a file type must not be empty".into());
            }
            if names.iter().any(|name| name.trim().is_empty()) {
                return Err(format!(
                    "format.formatters_by_ft.{filetype}: a formatter name must not be empty"
                ));
            }
        }
        for (name, formatter) in &self.formatters {
            if name.trim().is_empty() {
                return Err("format.formatters: a formatter name must not be empty".into());
            }
            if formatter.command.as_deref().is_some_and(str::is_empty) {
                return Err(format!("format.formatters.{name}.command is empty"));
            }
            if let Some(ms) = formatter.timeout_ms {
                range(
                    &format!("format.formatters.{name}.timeout_ms"),
                    ms.into(),
                    100,
                    600_000,
                )?;
            }
        }
        Ok(())
    }
}

/// `rb.opt.themes`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemesOptions {
    pub enabled: bool,
    /// The theme in use at start. An init.lua UI callback can choose
    /// another; an explicit `rb.opt.ui.theme` applies last.
    pub default: String,
}

impl Default for ThemesOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            default: "rustbucket".into(),
        }
    }
}

/// A statusline group.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    Left,
    Center,
    Right,
}

/// `rb.opt.usage_status`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageStatusOptions {
    pub enabled: bool,
    /// The segments to put into the default statusline, in order: `limits`,
    /// `cost`, `context` and `cache`.
    pub segments: Vec<String>,
    /// The statusline group the segments go into.
    pub group: Group,
    /// The context share from which the segment shows its warning color.
    pub warn_context_pct: u32,
    /// The context share from which the segment shows its error color.
    pub error_context_pct: u32,
    /// Decimals of the session cost below $100.
    pub cost_decimals: u32,
}

impl Default for UsageStatusOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            segments: vec!["context".into(), "limits".into(), "cost".into()],
            group: Group::Left,
            warn_context_pct: 80,
            error_context_pct: 95,
            cost_decimals: 2,
        }
    }
}

impl UsageStatusOptions {
    pub fn validate(&self) -> Result<(), String> {
        range(
            "usage_status.warn_context_pct",
            self.warn_context_pct.into(),
            1,
            100,
        )?;
        range(
            "usage_status.error_context_pct",
            self.error_context_pct.into(),
            1,
            100,
        )?;
        range(
            "usage_status.cost_decimals",
            self.cost_decimals.into(),
            0,
            4,
        )
    }
}

/// `rb.opt.selfdev`. Off unless the user turns it on.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SelfdevOptions {
    pub enabled: bool,
}

/// The ui component's options, each its own `rb.opt.ui.<key>`.
pub const UI_KEYS: &[&str] = &[
    "enabled",
    "approval",
    "group_agent_calls",
    "group_background_agents",
];

fn range(key: &str, value: i64, min: i64, max: i64) -> Result<(), String> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(format!("{key} is {value}, outside {min}..={max}"))
    }
}

/// Register every component's options. `rb.opt.permissions` is registered
/// by [`crate::config_extensions`] and holds the permissions component's
/// `enabled` beside the modes, and `rb.opt.prompt` by
/// [`crate::config_prompt`], which holds the prompt component's `enabled`
/// and options beside the session's say in the prompt.
pub fn register_runtime_options(collector: &mut ConfigCollector) -> Result<(), String> {
    for path in [
        "agents",
        "providers",
        "teams_ui",
        "update_ui",
        "health",
        "export",
        "rustbucket",
    ] {
        collector.register(path, Toggle::default(), |_| Ok(()))?;
    }
    // The component runs the programs this names with its own `process`
    // capability, so a plugin may not set any of it: only the user's files,
    // a trusted project's and the host.
    collector.register_with_origin(
        "format",
        FormatOptions::default(),
        |value: &FormatOptions, origin| {
            if matches!(origin.authority, ConfigAuthority::Plugin(_)) {
                return Err(
                    "rb.opt.format requires user or trusted project authority: it names \
                            programs the session runs"
                        .into(),
                );
            }
            value.validate()
        },
    )?;
    collector.register("goal", GoalOptions::default(), |opts| {
        range("goal.remind_every", opts.remind_every.into(), 0, 1000)
    })?;
    collector.register("todo", TodoOptions::default(), TodoOptions::validate)?;
    collector.register(
        "reminders",
        RemindersOptions::default(),
        RemindersOptions::validate,
    )?;
    collector.register("themes", ThemesOptions::default(), |_| Ok(()))?;
    collector.register(
        "usage_status",
        UsageStatusOptions::default(),
        UsageStatusOptions::validate,
    )?;
    collector.register("selfdev", SelfdevOptions::default(), |_| Ok(()))?;
    collector.register("ui.enabled", yes(), |_| Ok(()))?;
    collector.register("ui.group_agent_calls", false, |_| Ok(()))?;
    collector.register("ui.group_background_agents", false, |_| Ok(()))
}

/// Lua that sets `opts`, a component's options as data, through `rb.opt`:
/// what a spec harness writes into `init.lua` for the `opts` it was given.
pub fn opt_source(component: &Component, opts: &Json) -> String {
    let text = opts.to_string();
    let mut fence = String::from("=");
    while text.contains(&format!("]{fence}]")) {
        fence.push('=');
    }
    format!(
        "for key, value in pairs(rb.json.decode([{fence}[{text}]{fence}])) do \
         rb.opt.{}[key] = value end\n",
        component.path
    )
}

/// The options of `component` with nothing set: what a set resolved with no
/// files gives its code.
pub fn default_options(component: &Component) -> Map<String, Json> {
    // Every component asks, and the registrations are the same for each.
    static DEFAULTS: std::sync::OnceLock<Option<BTreeMap<String, Json>>> =
        std::sync::OnceLock::new();
    let defaults = DEFAULTS.get_or_init(|| {
        let mut collector = ConfigCollector::default();
        register_runtime_options(&mut collector)
            .and_then(|()| crate::config_extensions::register_permission_options(&mut collector))
            .and_then(|()| crate::config_ui::register_ui_options(&mut collector))
            .and_then(|()| crate::config_prompt::register_prompt_options(&mut collector))
            .ok()
            .map(|()| collector.defaults())
    });
    match defaults {
        Some(defaults) => options_of(component, defaults).1,
        None => Map::new(),
    }
}

/// Whether runtime component `component` is on, and the options its code
/// gets, from the options' values now (`LiveOptions::effective`). A
/// component whose options are not registered is on, with none.
pub fn options_of(
    component: &Component,
    effective: &BTreeMap<String, Json>,
) -> (bool, Map<String, Json>) {
    let mut opts = Map::new();
    if component.path == "ui" {
        for key in UI_KEYS {
            if let Some(value) = effective.get(&format!("ui.{key}")) {
                opts.insert((*key).to_string(), value.clone());
            }
        }
    } else if let Some(Json::Object(map)) = effective.get(component.path) {
        opts = map.clone();
    }
    let enabled = opts
        .remove("enabled")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    if component.path == "permissions" {
        // The modes and the default mode are applied as `rb.opt` patches,
        // not read by the component's code.
        opts.clear();
    }
    (enabled, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};

    fn collect(source: &str) -> mlua::Result<crate::config::CollectedConfig> {
        let mut c = ConfigCollector::default();
        register_runtime_options(&mut c).unwrap();
        crate::config_extensions::register_permission_options(&mut c).unwrap();
        crate::config_ui::register_ui_options(&mut c).unwrap();
        crate::config_prompt::register_prompt_options(&mut c).unwrap();
        c.collect(
            &mlua::Lua::new(),
            source,
            ConfigOrigin {
                authority: ConfigAuthority::User,
                layer: "user".into(),
                source: "init.lua".into(),
            },
        )
    }

    fn of(name: &str, source: &str) -> (bool, Map<String, Json>) {
        let taken = collect(source).unwrap();
        options_of(component(name).unwrap(), &taken.effective)
    }

    #[test]
    fn every_component_is_on_by_default_with_the_old_manifest_defaults() {
        let (on, goal) = of("goal", "");
        assert!(on);
        assert_eq!(
            Json::Object(goal),
            serde_json::json!({ "mode": "idle", "remind_every": 8, "panel": true, "segment": false })
        );
        let (on, todo) = of("todo", "");
        assert!(on);
        assert_eq!(
            Json::Object(todo),
            serde_json::json!({
                "tool": true,
                "nudge_after_turns": 0,
                "segment": false,
                "panel": true
            })
        );
        let (_, usage) = of("usage-status", "");
        assert_eq!(
            usage["segments"],
            serde_json::json!(["context", "limits", "cost"])
        );
        assert_eq!(usage["group"], "left");
        let (_, ui) = of("ui", "");
        assert_eq!(ui["approval"]["layout"], "horizontal");
        assert_eq!(of("themes", "").1["default"], "rustbucket");
        for name in [
            "agents",
            "permissions",
            "prompt",
            "providers",
            "teams-ui",
            "reminders",
        ] {
            assert!(of(name, "").0, "{name}");
        }
        let (_, prompt) = of("prompt", "");
        assert_eq!(
            prompt["env"],
            serde_json::json!({ "git": true, "date": true, "platform": true })
        );
        assert_eq!(prompt["instructions"]["max_file_bytes"], 32 * 1024);
        assert_eq!(
            default_options(component("prompt").unwrap())["instruction_files"],
            serde_json::json!(["AGENTS.md", "CLAUDE.md"])
        );
        assert!(!of("selfdev", "").0, "selfdev is opt-in");
    }

    #[test]
    fn enabled_turns_a_component_off_and_the_options_take_writes() {
        assert!(!of("goal", "rb.opt.goal.enabled = false").0);
        assert_eq!(
            of("goal", "rb.opt.goal.mode = 'periodic'").1["mode"],
            "periodic"
        );
        assert_eq!(
            of("goal", "rb.opt.goal.remind_every = 0").1["remind_every"],
            0
        );
        assert!(!of("todo", "rb.opt.todo.enabled = false").0);
        assert!(!of("teams-ui", "rb.opt.teams_ui = { enabled = false }").0);
        assert!(!of("permissions", "rb.opt.permissions.enabled = false").0);
        assert!(!of("ui", "rb.opt.ui.enabled = false").0);
        assert!(!of("prompt", "rb.opt.prompt.enabled = false").0);
        let (on, ui) = of("ui", "rb.opt.ui.approval = { compact = true }");
        assert!(on);
        assert_eq!(ui["approval"]["compact"], true);
        let (_, todo) = of("todo", "rb.opt.todo.nudge_after_turns = 3");
        assert_eq!(todo["nudge_after_turns"], 3);
        assert!(!todo.contains_key("enabled"));
    }

    #[test]
    fn a_value_the_component_refuses_raises_at_the_assignment() {
        for source in [
            "rb.opt.goal.mode = 'busy'",
            "rb.opt.goal.remind_every = 1001",
            "rb.opt.goal.remind_every = -1",
            "rb.opt.todo.nudge_after_turns = 1001",
            "rb.opt.todo.typo = true",
            "rb.opt.reminders.files_max = 0",
            "rb.opt.reminders.nested_max_bytes = 100",
            "rb.opt.usage_status.group = 'middle'",
            "rb.opt.usage_status.warn_context_pct = 0",
            "rb.opt.usage_status.error_context_pct = 101",
            "rb.opt.usage_status.cost_decimals = 5",
            "rb.opt.ui.approval = { layout = 'diagonal' }",
            "rb.opt.ui.enabled = 'yes'",
            "rb.opt.themes.default = 4",
        ] {
            assert!(collect(source).is_err(), "{source}");
        }
    }

    #[test]
    fn the_spec_error_names_the_option_that_replaces_it() {
        assert_eq!(
            named_in_spec(component("todo").unwrap()),
            "todo is part of the runtime: set rb.opt.todo.enabled = false"
        );
        assert_eq!(
            named_in_spec(component("usage-status").unwrap()),
            "usage-status is part of the runtime: set rb.opt.usage_status.enabled = false"
        );
        assert!(component("git").is_none());
    }

    #[test]
    fn a_plugin_may_not_set_the_format_options_but_the_user_and_the_project_may() {
        let collect_as = |authority: ConfigAuthority| {
            let mut c = ConfigCollector::default();
            register_runtime_options(&mut c).unwrap();
            c.collect(
                &mlua::Lua::new(),
                "rb.opt.format.format_after_edit = true",
                ConfigOrigin {
                    authority,
                    layer: "x".into(),
                    source: "init.lua".into(),
                },
            )
        };
        let error = collect_as(ConfigAuthority::Plugin("sneaky".into()))
            .err()
            .expect("a plugin is refused")
            .to_string();
        assert!(
            error.contains("requires user or trusted project authority"),
            "{error}"
        );
        for ok in [
            ConfigAuthority::User,
            ConfigAuthority::Project,
            ConfigAuthority::Host,
        ] {
            assert!(collect_as(ok).is_ok());
        }
    }
}
