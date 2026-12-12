//! `/settings`: what the load left at a path and where it came from, saving
//! to the user's `settings.json` (which wins over `init.lua`), and the one
//! notice that a saved value hides what `init.lua` set.

use super::mode_persistence::opened_mode;
use super::*;
use rb_ipc::{SettingChange, SettingField};
use serde_json::{Value, json};

const INIT: &str = "rb.providers.register('anthropic')\n\
    rb.opt.themes = { default = 'dusk' }\n";
const REVIEWER_MODEL: &str = "permissions.modes.auto.reviewer.model";
const REVIEWER_PROVIDER: &str = "permissions.modes.auto.reviewer.provider";

fn engine_with(
    dir: &rb_testing::TestDir,
    init: &str,
    saved: Option<Value>,
) -> (Arc<Engine>, String) {
    let config = crate::testing::fake_config_in(dir, &["anthropic"]);
    std::fs::write(config.paths.init_lua_path(), init).unwrap();
    if let Some(saved) = saved {
        std::fs::write(config.paths.settings_path(), saved.to_string()).unwrap();
    }
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    (
        Arc::new(build_engine(config).unwrap()),
        cwd.to_string_lossy().into_owned(),
    )
}

async fn open(app: &Arc<Engine>, cwd: &str) -> (String, Vec<ServerEvent>) {
    let events = app
        .open_session(None, "anthropic".into(), "m".into(), cwd.to_string())
        .await
        .unwrap();
    (opened_mode(&events).0.to_string(), events)
}

fn answer(events: Vec<ServerEvent>) -> (Vec<SettingField>, Option<String>) {
    match events.into_iter().next() {
        Some(ServerEvent::Settings { fields, error, .. }) => (fields, error),
        other => panic!("not a Settings answer: {other:?}"),
    }
}

fn saved(app: &Engine) -> Value {
    serde_json::from_str(&std::fs::read_to_string(app.paths.settings_path()).unwrap()).unwrap()
}

fn change(path: &str, value: Option<Value>) -> SettingChange {
    SettingChange {
        path: path.into(),
        value,
    }
}

#[tokio::test]
async fn a_field_names_every_file_that_sets_it_and_what_is_in_effect() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(
        &dir,
        INIT,
        Some(json!({ "opt": { "themes": { "default": "nord" } } })),
    );
    let (id, _) = open(&app, &cwd).await;
    let paths = vec![
        "themes.default".to_string(),
        "permissions.default_mode".to_string(),
        "permissions.modes.auto.reviewer.effort".to_string(),
        REVIEWER_MODEL.to_string(),
    ];
    let (fields, error) = answer(app.get_settings(&id, paths).await.unwrap());
    assert_eq!(error, None);
    let theme = &fields[0];
    assert_eq!(theme.value, Some(json!("nord")));
    assert_eq!(theme.saved, Some(json!("nord")));
    let sources: Vec<(&str, &Value)> = theme
        .sources
        .iter()
        .map(|source| (source.source.as_str(), &source.value))
        .collect();
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert_eq!(
        sources[0].0, "init.lua:2",
        "named as it is in the config dir"
    );
    assert_eq!(sources[0].1, &json!("dusk"));
    assert_eq!(sources[1], ("settings.json", &json!("nord")));
    // Nothing sets these: the value in effect is the default.
    assert_eq!(fields[1].value, Some(json!("auto")));
    assert!(fields[1].sources.is_empty());
    let modes: Vec<&Value> = fields[1].choices.iter().map(|c| &c.value).collect();
    assert!(modes.contains(&&json!("auto")) && modes.contains(&&json!("plan")));
    assert!(
        !modes.contains(&&json!("dangerous")),
        "a launch-only mode is no default"
    );
    assert_eq!(fields[2].value, Some(json!("low")));
    assert_eq!(fields[2].choices.len(), 4);
    assert_eq!(fields[3].value, None, "no reviewer is guessed");
}

#[tokio::test]
async fn saving_the_reviewer_brings_a_session_to_auto() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, INIT, None);
    let (id, events) = open(&app, &cwd).await;
    assert_eq!(opened_mode(&events).1, "regular");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.attach_writer(&id, tx).await.unwrap();
    let (fields, error) = answer(
        app.set_settings(
            &id,
            vec![
                change(REVIEWER_PROVIDER, Some(json!("anthropic"))),
                change(REVIEWER_MODEL, Some(json!("claude-haiku-4-5"))),
            ],
            vec![REVIEWER_MODEL.to_string()],
        )
        .await
        .unwrap(),
    );
    assert_eq!(error, None);
    assert_eq!(fields[0].value, Some(json!("claude-haiku-4-5")));
    assert_eq!(
        saved(&app)["opt"]["permissions"]["modes"]["auto"]["reviewer"],
        json!({ "provider": "anthropic", "model": "claude-haiku-4-5" })
    );
    assert_eq!(
        app.get_runtime(&id).await.unwrap().current_mode().await,
        "auto"
    );
    let mut told = Vec::new();
    while let Ok(message) = rx.try_recv() {
        told.push(format!("{message:?}"));
    }
    let told = told.join("\n");
    assert!(told.contains("PermissionModeChanged"), "{told}");
    assert!(
        !told.contains("config reloaded"),
        "a saved setting is no /reload: {told}"
    );
}

#[tokio::test]
async fn a_refused_change_writes_nothing_and_says_why() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, INIT, None);
    let (id, _) = open(&app, &cwd).await;
    for (path, value, why) in [
        ("permissions.nope", json!(1), "unknown field `nope`"),
        ("nothing.here", json!(1), "is no setting"),
        ("../escape", json!(1), "is no setting"),
        (
            "permissions.default_mode",
            json!(7),
            "rb.opt.permissions.default_mode",
        ),
        (
            "permissions.default_mode",
            json!("dangerous"),
            "not a mode a session starts in",
        ),
        (
            REVIEWER_MODEL,
            json!(""),
            "rb.opt.permissions.modes.auto.reviewer.model",
        ),
    ] {
        let (_, error) = answer(
            app.set_settings(&id, vec![change(path, Some(value))], vec![path.to_string()])
                .await
                .unwrap(),
        );
        let error = error.unwrap_or_default();
        assert!(error.contains(why), "{path}: {error}");
    }
    assert!(!app.paths.settings_path().exists());
}

#[tokio::test]
async fn removing_a_saved_value_brings_init_lua_back() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(
        &dir,
        INIT,
        Some(
            json!({ "opt": { "themes": { "default": "nord" } }, "model": { "provider": "anthropic", "model": "m" } }),
        ),
    );
    let (id, _) = open(&app, &cwd).await;
    let (fields, error) = answer(
        app.set_settings(
            &id,
            vec![change("themes.default", None)],
            vec!["themes.default".into()],
        )
        .await
        .unwrap(),
    );
    assert_eq!(error, None);
    assert_eq!(fields[0].saved, None);
    assert_eq!(fields[0].value, Some(json!("dusk")));
    assert_eq!(fields[0].sources.len(), 1);
    assert_eq!(
        saved(&app),
        json!({ "opt": {}, "model": { "provider": "anthropic", "model": "m" } })
    );
}

#[tokio::test]
async fn a_saved_value_that_hides_init_lua_is_told_once() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(
        &dir,
        INIT,
        Some(json!({ "opt": { "themes": { "default": "nord" } } })),
    );
    let told = |events: &[ServerEvent]| {
        events.iter().any(|event| {
            matches!(event, ServerEvent::MessageAdded { message }
                if format!("{:?}", message.content).contains("overrides init.lua:2: dusk"))
        })
    };
    let (_, first) = open(&app, &cwd).await;
    assert!(told(&first), "{first:?}");
    let (_, second) = open(&app, &cwd).await;
    assert!(!told(&second));
    // A new value hides init.lua's again: told again.
    std::fs::write(
        app.paths.settings_path(),
        json!({ "opt": { "themes": { "default": "one-light" } } }).to_string(),
    )
    .unwrap();
    let (_, third) = open(&app, &cwd).await;
    assert!(third.iter().any(
        |event| matches!(event, ServerEvent::MessageAdded { message }
        if format!("{:?}", message.content).contains("one-light"))
    ));
}

#[tokio::test]
async fn a_settings_file_that_does_not_parse_is_not_written_over() {
    let dir = rb_testing::TestDir::new();
    let (app, cwd) = engine_with(&dir, INIT, None);
    let (id, _) = open(&app, &cwd).await;
    let typo = r#"{ "opt": { "themes": { "default": "nord" }, } }"#;
    std::fs::write(app.paths.settings_path(), typo).unwrap();
    let (_, error) = answer(
        app.set_settings(
            &id,
            vec![change(REVIEWER_MODEL, Some(json!("m")))],
            vec![REVIEWER_MODEL.to_string()],
        )
        .await
        .unwrap(),
    );
    let error = error.unwrap_or_default();
    assert!(error.contains("nothing was saved"), "{error}");
    assert!(error.contains("settings.json"), "{error}");
    assert_eq!(
        std::fs::read_to_string(app.paths.settings_path()).unwrap(),
        typo
    );
}
