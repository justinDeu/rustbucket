//! `models` as a list, a map or a function, from Lua to the catalog.

use super::LuaHost;
use super::providers_models::take_reports;
use rb_providers::ReasoningEffort;
use rb_providers::config::ProviderConfig;
use rb_providers::models::merge::{ModelCatalog, ModelSelection};
use rb_providers::models::overrides::Thinking;
use rb_providers::models::types::Registry;

const P: &str = "openai-chatgpt";

const REGISTRY: &str = r#"{"openai":{"models":{
  "gpt-5.4":{"id":"gpt-5.4","tool_call":true,"limit":{"context":1050000,"output":128000},
    "cost":{"input":2.5,"output":15.0}},
  "gpt-5.4-mini":{"id":"gpt-5.4-mini","tool_call":true,"limit":{"context":400000,"output":64000}}
}}}"#;

fn host() -> LuaHost {
    LuaHost::new().unwrap()
}

fn run(host: &LuaHost, source: &str) -> mlua::Result<()> {
    host.lua().load(source).exec()
}

fn declared(host: &LuaHost, name: &str) -> ProviderConfig {
    let registry = host.providers_registry();
    let registry = registry.lock().unwrap();
    registry.get(name).cloned().unwrap()
}

fn catalog(host: &LuaHost) -> ModelCatalog {
    let mut providers = host.providers_registry().lock().unwrap().all();
    for p in &mut providers {
        p.registry_filter = None;
    }
    ModelCatalog::build(
        providers,
        &Registry::from_json_str(REGISTRY).unwrap(),
        ModelSelection::default(),
    )
}

/// The `rb.providers.add` of a codex provider named like the built-in one,
/// with `models` as the Lua text `models`.
fn add(host: &LuaHost, models: &str) -> mlua::Result<()> {
    run(
        host,
        &format!(
            "rb.providers.add {{ name = '{P}', kind = 'openai-codex', default_model = 'gpt-5.4', \
             models = {models} }}"
        ),
    )
}

fn error_of(models: &str) -> String {
    let host = host();
    add(&host, models).unwrap_err().to_string()
}

#[test]
fn provider_concurrency_is_optional_and_checked() {
    let host = host();
    add(&host, "{}").unwrap();
    assert_eq!(declared(&host, P).max_concurrent_requests, None);
    let old = format!("rb.providers.register('{P}', {{max_concurrent=2}})");
    let error = run(&host, &old).unwrap_err();
    assert!(error.to_string().contains("use max_concurrent_requests"));
    for value in ["-1", "1.5", "'2'", "65536"] {
        let source = format!("rb.providers.register('{P}', {{max_concurrent_requests={value}}})");
        assert!(run(&host, &source).is_err(), "{source}");
    }
    run(
        &host,
        &format!(
            "rb.providers.register('{P}', {{max_concurrent_requests=2}})
        assert(rb.providers.get('{P}').max_concurrent_requests == 2)"
        ),
    )
    .unwrap();
    assert_eq!(declared(&host, P).max_concurrent_requests, Some(2));
}

#[test]
fn a_list_of_names_is_the_menu_hint_it_always_was() {
    let host = host();
    add(&host, "{ 'gpt-5.4', 'gpt-5.4-mini' }").unwrap();
    let cfg = declared(&host, P);
    assert_eq!(cfg.models, ["gpt-5.4", "gpt-5.4-mini"]);
    assert!(cfg.model_overrides.is_empty());
}

#[test]
fn a_map_states_every_field_and_adds_its_models_to_the_menu() {
    let host = host();
    add(
        &host,
        r#"{
          ["gpt-5.4"] = {
            context_window = 272000, max_output_tokens = 64000,
            efforts = { "low", "medium", "high" }, default_effort = "medium",
            effort_names = { low = "minimal" },
            thinking = "always", modalities = { input = { "text", "image" } },
            pricing = { input = 1.5, output = 9, cache_read = 0.2, cache_write = 2 },
          },
          ["gpt-5.4-mini"] = { context_window = 100000 },
        }"#,
    )
    .unwrap();
    let cfg = declared(&host, P);
    // The hint is untouched; the catalog adds the map's models to the menu.
    assert!(cfg.models.is_empty());
    assert_eq!(
        catalog(&host).list_models_for_provider(P).unwrap(),
        ["gpt-5.4", "gpt-5.4-mini"]
    );
    let full = &cfg.model_overrides.models["gpt-5.4"];
    assert_eq!(full.context_window, Some(272_000));
    assert_eq!(full.max_output_tokens, Some(64_000));
    assert_eq!(
        full.efforts,
        Some(vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High
        ])
    );
    assert_eq!(full.default_effort, Some(ReasoningEffort::Medium));
    assert_eq!(
        full.effort_names.as_ref().unwrap()[&ReasoningEffort::Low],
        "minimal"
    );
    assert_eq!(full.thinking, Some(Thinking::Always));
    assert_eq!(
        full.input_modalities,
        Some(vec!["text".to_string(), "image".to_string()])
    );
    let price = full.pricing.unwrap();
    assert_eq!(
        (
            price.input,
            price.output,
            price.cache_read,
            price.cache_write
        ),
        (Some(1.5), Some(9.0), Some(0.2), Some(2.0))
    );
    assert_eq!(
        cfg.model_overrides.models["gpt-5.4-mini"].context_window,
        Some(100_000)
    );
}

#[test]
fn effort_names_alone_create_a_policy_in_map_and_function_forms() {
    for models in [
        "{ ['gpt-5.4'] = { effort_names = { low = 'minimal' } } }",
        "function(list) list[1].effort_names = { low = 'minimal' } end",
    ] {
        let host = host();
        add(&host, models).unwrap();
        let catalog = catalog(&host);
        catalog.set_served_slugs(P, vec!["gpt-5.4".into()]);
        catalog.refresh_lua_layers();
        let policy = catalog.effort_policy(P, "gpt-5.4").unwrap();
        assert_eq!(
            policy.effort_names.unwrap()[&ReasoningEffort::Low],
            "minimal"
        );
        assert!(catalog.effort_policy(P, "gpt-5.4-mini").is_none());
    }
}

#[test]
fn invalid_effort_names_identify_the_model_and_field() {
    for value in [
        "'minimal'",
        "{ bad = 'minimal' }",
        "{ low = 1 }",
        "{ low = ' ' }",
        "{ low = 'a', LOW = 'b' }",
    ] {
        let error = error_of(&format!("{{ main = {{ effort_names = {value} }} }}"));
        assert!(
            error.contains("main") && error.contains("effort_names"),
            "{error}"
        );
    }
}

#[test]
fn register_takes_the_map_form_for_a_catalog_entry() {
    let host = host();
    run(
        &host,
        &format!(
            "rb.providers.catalog {{ ['{P}'] = {{ kind = 'openai-codex', default_model = 'gpt-5.4' }} }}\n\
             rb.providers.register('{P}', {{ models = {{ ['gpt-5.4'] = {{ context_window = 272000 }} }} }})"
        ),
    )
    .unwrap();
    let cfg = declared(&host, P);
    assert!(cfg.registered);
    assert_eq!(catalog(&host).context_window(P, "gpt-5.4"), Some(272_000));
}

#[test]
fn an_unknown_field_is_an_error_that_names_it() {
    let message = error_of("{ ['gpt-5.4'] = { context_windw = 1 } }");
    assert!(message.contains("context_windw"), "{message}");
    assert!(message.contains("gpt-5.4"), "{message}");
    let message =
        error_of("{ ['gpt-5.4'] = { modalities = { input = { 'text' }, output = {} } } }");
    assert!(message.contains("modalities.output"), "{message}");
    let message = error_of("{ ['gpt-5.4'] = { pricing = { total = 1 } } }");
    assert!(message.contains("pricing.total"), "{message}");
}

#[test]
fn a_field_of_the_wrong_type_or_value_is_an_error_that_names_it() {
    for (models, field) in [
        ("{ x = { context_window = 'big' } }", "context_window"),
        ("{ x = { context_window = 0 } }", "context_window"),
        ("{ x = { context_window = 1.5 } }", "context_window"),
        ("{ x = { max_output_tokens = -4 } }", "max_output_tokens"),
        ("{ x = { efforts = { 'loud' } } }", "efforts"),
        ("{ x = { efforts = {} } }", "efforts"),
        ("{ x = { efforts = 'low' } }", "efforts"),
        ("{ x = { default_effort = 3 } }", "default_effort"),
        ("{ x = { thinking = 'sometimes' } }", "thinking"),
        ("{ x = { modalities = { 'text' } } }", "modalities"),
        ("{ x = { pricing = { input = 'free' } } }", "pricing.input"),
        ("{ x = { pricing = { input = -1 } } }", "pricing.input"),
        ("{ x = 5 }", "x"),
    ] {
        let message = error_of(models);
        assert!(message.contains(field), "{models}: {message}");
    }
    let message = error_of("{ x = { efforts = { 'low' }, default_effort = 'high' } }");
    assert!(message.contains("default_effort"), "{message}");
    let message = error_of("{ 'a', b = {} }");
    assert!(message.contains("models"), "{message}");
}

#[test]
fn a_function_edits_the_merged_list_in_the_daemon_vm() {
    let host = host();
    add(
        &host,
        r#"function(list)
          seen = {}
          for _, m in ipairs(list) do
            seen[#seen + 1] = m.id .. "=" .. tostring(m.context_window)
            if m.context_window and m.context_window > 272000 then
              m.context_window = 272000
            end
          end
          list[#list + 1] = { id = "gpt-5.4-extra", context_window = 50000, thinking = "never" }
          -- edited in place, nothing returned
        end"#,
    )
    .unwrap();
    let catalog = catalog(&host);
    catalog.set_served_slugs(P, vec!["gpt-5.4".into(), "gpt-5.4-mini".into()]);
    catalog.set_served_windows(P, [("gpt-5.4".to_string(), 372_000)].into());
    catalog.refresh_lua_layers();

    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(272_000));
    assert_eq!(catalog.context_window(P, "gpt-5.4-mini"), Some(272_000));
    assert_eq!(catalog.context_window(P, "gpt-5.4-extra"), Some(50_000));
    assert_eq!(
        catalog.effort_policy(P, "gpt-5.4-extra").unwrap().thinking,
        Some(Thinking::Never)
    );
    let seen: String = host
        .lua()
        .globals()
        .get("seen")
        .map(|t: mlua::Table| {
            t.sequence_values::<String>()
                .map(|v| v.unwrap())
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap();
    assert_eq!(seen, "gpt-5.4=372000,gpt-5.4-mini=400000");
    assert!(
        catalog.diagnostics().is_empty(),
        "{:?}",
        catalog.diagnostics()
    );
}

#[test]
fn a_function_that_raises_keeps_the_list_and_records_a_diagnostic() {
    let host = host();
    add(&host, "function(list) error('no models today') end").unwrap();
    let catalog = catalog(&host);
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(1_050_000));
    let diagnostics = catalog.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].contains("no models today"),
        "{diagnostics:?}"
    );
}

#[test]
fn a_function_that_returns_a_bad_list_keeps_the_list_and_names_the_field() {
    for (body, needle) in [
        (
            "return { { id = 'gpt-5.4', context_windw = 1 } }",
            "context_windw",
        ),
        ("return { { context_window = 1 } }", "id"),
        ("return 5", "must return the list"),
        ("return { 'gpt-5.4' }", "not a table"),
    ] {
        let host = host();
        add(&host, &format!("function(list) {body} end")).unwrap();
        let catalog = catalog(&host);
        catalog.refresh_lua_layers();
        assert_eq!(
            catalog.context_window(P, "gpt-5.4"),
            Some(1_050_000),
            "{body}"
        );
        let diagnostics = catalog.diagnostics();
        assert!(
            diagnostics.iter().any(|d| d.contains(needle)),
            "{body}: {diagnostics:?}"
        );
    }
}

#[test]
fn a_function_that_never_returns_is_cut_off_and_keeps_the_list() {
    let host = host();
    add(&host, "function(list) while true do end end").unwrap();
    let catalog = catalog(&host);
    // The loop never ends: the refresh returns only because the budget cut
    // it off, and the diagnostic below says so.
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(1_050_000));
    let diagnostics = catalog.diagnostics();
    assert!(
        diagnostics.iter().any(|d| d.contains("time budget")),
        "{diagnostics:?}"
    );
}

use rb_providers::TransportLimits;

#[test]
fn a_model_states_transport_limits_in_the_map_form() {
    let host = host();
    add(
        &host,
        "{ ['gpt-5.4'] = { transport = { max_retries = 6, max_retry_delay_secs = 15, stream_idle_timeout_secs = 1800 } },
           ['gpt-5.4-mini'] = { transport = { max_retries = 0 } } }",
    )
    .unwrap();
    let catalog = catalog(&host);
    assert_eq!(
        catalog.transport_limits(P, "gpt-5.4"),
        TransportLimits {
            max_retries: Some(6),
            max_retry_delay_secs: Some(15),
            stream_idle_timeout_secs: Some(1800)
        }
    );
    // A field the model leaves out stays open for the global setting.
    assert_eq!(
        catalog.transport_limits(P, "gpt-5.4-mini"),
        TransportLimits {
            max_retries: Some(0),
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: None
        }
    );
    assert!(catalog.transport_limits(P, "other").is_empty());
}

#[test]
fn a_provider_states_transport_limits_and_a_model_goes_over_them() {
    let host = host();
    run(
        &host,
        &format!(
            "rb.providers.add {{ name = '{P}', kind = 'openai-codex', default_model = 'gpt-5.4',
               transport = {{ max_retries = 2, stream_idle_timeout_secs = 120 }},
               models = {{ ['gpt-5.4'] = {{ transport = {{ max_retries = 6 }} }} }} }}"
        ),
    )
    .unwrap();
    let catalog = catalog(&host);
    // Model over provider, field by field.
    assert_eq!(
        catalog.transport_limits(P, "gpt-5.4"),
        TransportLimits {
            max_retries: Some(6),
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: Some(120)
        }
    );
    // A model with no entry gets the provider's.
    assert_eq!(
        catalog.transport_limits(P, "gpt-5.4-mini"),
        TransportLimits {
            max_retries: Some(2),
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: Some(120)
        }
    );
}

#[test]
fn register_takes_provider_transport_for_a_catalog_entry() {
    let host = host();
    run(
        &host,
        &format!(
            "rb.providers.catalog {{ ['{P}'] = {{ kind = 'openai-codex', default_model = 'gpt-5.4' }} }}\n\
             rb.providers.register('{P}', {{ transport = {{ stream_idle_timeout_secs = 0 }} }})"
        ),
    )
    .unwrap();
    assert_eq!(
        declared(&host, P).transport,
        TransportLimits {
            max_retries: None,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: Some(0)
        }
    );
}

#[test]
fn a_models_function_can_return_transport_limits() {
    let host = host();
    add(
        &host,
        "function(list)
           for _, m in ipairs(list) do
             if m.id == 'gpt-5.4' then m.transport = { max_retries = 9 } end
           end
           return list
         end",
    )
    .unwrap();
    let catalog = catalog(&host);
    catalog.refresh_lua_layers();
    assert_eq!(catalog.transport_limits(P, "gpt-5.4").max_retries, Some(9));
}

#[test]
fn a_bad_transport_field_is_reported_and_dropped_not_raised() {
    for (models, field) in [
        ("{ x = { transport = 5 } }", "transport"),
        (
            "{ x = { transport = { max_retries = 'many' } } }",
            "max_retries",
        ),
        (
            "{ x = { transport = { max_retries = -1 } } }",
            "max_retries",
        ),
        (
            "{ x = { transport = { max_retries = 1.5 } } }",
            "max_retries",
        ),
        (
            "{ x = { transport = { stream_idle_timeout_secs = '30' } } }",
            "stream_idle_timeout_secs",
        ),
        ("{ x = { transport = { retries = 3 } } }", "retries"),
    ] {
        let host = host();
        add(&host, models).unwrap_or_else(|e| panic!("{models}: {e}"));
        let reports = take_reports(host.lua());
        assert_eq!(reports.len(), 1, "{models}: {reports:?}");
        assert!(reports[0].1.contains(field), "{models}: {reports:?}");
        assert!(reports[0].1.contains("transport"), "{models}: {reports:?}");
        // The rest of the entry and the provider still register.
        assert!(declared(&host, P).registered);
        assert!(declared(&host, P).model_overrides.models.contains_key("x"));
    }
    let host = host();
    run(
        &host,
        &format!(
            "rb.providers.add {{ name = '{P}', kind = 'openai-codex', default_model = 'm',
               transport = {{ max_retries = 'x' }} }}"
        ),
    )
    .unwrap();
    let reports = take_reports(host.lua());
    assert!(reports[0].1.contains("max_retries"), "{reports:?}");
    assert!(declared(&host, P).transport.is_empty());
}

#[test]
fn a_models_function_returning_a_bad_transport_drops_it_and_keeps_the_rest() {
    let host = host();
    add(
        &host,
        "function(list)
           list[1].transport = { max_retries = 'x', stream_idle_timeout_secs = 30 }
           list[2].context_window = 12345
           return list
         end",
    )
    .unwrap();
    let catalog = catalog(&host);
    catalog.refresh_lua_layers();
    let first = catalog.transport_limits(P, "gpt-5.4");
    assert_eq!(first.max_retries, None);
    assert_eq!(first.stream_idle_timeout_secs, Some(30));
    assert!(
        !catalog
            .diagnostics()
            .iter()
            .any(|d| d.contains("function failed")),
        "{:?}",
        catalog.diagnostics()
    );
    let reports = take_reports(host.lua());
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].1.contains("max_retries"), "{reports:?}");
    // The function's definition location: a file and a line.
    assert!(
        reports[0]
            .0
            .rsplit_once(':')
            .is_some_and(|(_, line)| line.parse::<u32>().is_ok()),
        "{reports:?}"
    );
}

#[test]
fn one_bad_transport_field_keeps_its_valid_siblings() {
    let host = host();
    add(
        &host,
        "{ x = { transport = { max_retries = 'x', stream_idle_timeout_secs = 30, retries = 2 } } }",
    )
    .unwrap();
    let limits = declared(&host, P).model_overrides.models["x"].transport;
    assert_eq!(limits.max_retries, None);
    assert_eq!(limits.stream_idle_timeout_secs, Some(30));
    let reports = take_reports(host.lua());
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(reports.iter().any(|r| r.1.contains("max_retries")));
    assert!(reports.iter().any(|r| r.1.contains("retries\"")));
}
