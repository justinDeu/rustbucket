//! The catalog's Lua layer: what the user's `models` option does to the
//! effective value of each field, and what reads it.

use super::merge::{ModelCatalog, ModelSelection};
use super::overrides::{
    ModelEntry, ModelOverride, ModelOverrides, ModelsFunction, PriceOverride, Thinking,
};
use super::types::Registry;
use crate::ReasoningEffort;
use crate::config::ProviderConfig;
use rb_schema::usage::ModelPricing;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const REGISTRY: &str = r#"{"openai":{"models":{
  "gpt-5.4":{"id":"gpt-5.4","tool_call":true,"reasoning":true,
    "limit":{"context":1050000,"output":128000},
    "cost":{"input":2.5,"output":15.0},
    "modalities":{"input":["text","image"],"output":["text"]}},
  "gpt-5.4-mini":{"id":"gpt-5.4-mini","tool_call":true,
    "limit":{"context":400000,"output":64000},
    "modalities":{"input":["text"],"output":["text"]}}
}}}"#;

fn provider(overrides: ModelOverrides) -> ProviderConfig {
    let mut cfg = crate::config::builtin_catalog()
        .into_iter()
        .find(|p| p.name == "openai-chatgpt")
        .unwrap();
    cfg.registered = true;
    cfg.registry_filter = None;
    cfg.models = Vec::new();
    cfg.model_overrides = overrides;
    cfg
}

fn catalog(overrides: ModelOverrides) -> ModelCatalog {
    ModelCatalog::build(
        vec![provider(overrides)],
        &Registry::from_json_str(REGISTRY).unwrap(),
        ModelSelection::default(),
    )
}

fn stated(model: &str, fields: ModelOverride) -> ModelOverrides {
    ModelOverrides {
        models: BTreeMap::from([(model.to_string(), fields)]),
        function: None,
    }
}

fn clamp(context_window: u32) -> ModelOverride {
    ModelOverride {
        context_window: Some(context_window),
        ..Default::default()
    }
}

const P: &str = "openai-chatgpt";

#[test]
fn a_map_entry_wins_over_the_registry_and_the_served_window() {
    let catalog = catalog(stated("gpt-5.4", clamp(272_000)));
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(272_000));

    // The Codex backend serves 372k against the registry's 1.05M. The user's
    // 272k stays the window.
    catalog.set_served_windows(P, [("gpt-5.4".to_string(), 372_000)].into());
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(272_000));
    assert_eq!(catalog.served_context_window(P, "gpt-5.4"), Some(372_000));
    assert_eq!(
        catalog.registry_context_window(P, "gpt-5.4"),
        Some(1_050_000)
    );

    // A model the user did not name keeps the served window, then the
    // registry's.
    assert_eq!(catalog.context_window(P, "gpt-5.4-mini"), Some(400_000));
    catalog.set_served_windows(P, [("gpt-5.4-mini".to_string(), 300_000)].into());
    assert_eq!(catalog.context_window(P, "gpt-5.4-mini"), Some(300_000));
}

#[test]
fn a_map_entry_applies_per_field() {
    let catalog = catalog(stated(
        "gpt-5.4",
        ModelOverride {
            max_output_tokens: Some(32_000),
            ..Default::default()
        },
    ));
    assert_eq!(catalog.max_output_tokens(P, "gpt-5.4"), Some(32_000));
    // The window is the registry's: the entry stated none.
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(1_050_000));
    let limit = catalog.output_limit(P, "gpt-5.4", None);
    assert_eq!(limit.ceiling, Some(32_000));
    assert_eq!(limit.default, Some(32_000));
}

#[test]
fn a_value_larger_than_served_wins_and_logs_a_warning() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer({
            let sink = sink.clone();
            move || sink.clone()
        })
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        let catalog = catalog(stated("gpt-5.4", clamp(500_000)));
        catalog.set_served_windows(P, [("gpt-5.4".to_string(), 372_000)].into());
        catalog.refresh_lua_layers();
        assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(500_000));
    });
    let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("WARN"), "{log}");
    assert!(
        log.contains("larger than the one the provider serves"),
        "{log}"
    );
}

#[test]
fn a_smaller_value_does_not_warn() {
    let catalog = catalog(stated("gpt-5.4", clamp(272_000)));
    catalog.set_served_windows(P, [("gpt-5.4".to_string(), 372_000)].into());
    catalog.refresh_lua_layers();
    assert!(catalog.diagnostics().is_empty());
}

#[test]
fn map_keys_join_the_menu_even_when_a_served_list_is_in_use() {
    let catalog = catalog(stated("gpt-5.4-custom", clamp(100_000)));
    let listed = catalog.list_models_for_provider(P).unwrap();
    assert!(listed.contains(&"gpt-5.4-custom".to_string()), "{listed:?}");

    let mut served = vec!["gpt-5.4".to_string()];
    catalog.apply_menu(P, &mut served);
    assert_eq!(served, ["gpt-5.4", "gpt-5.4-custom"]);
}

fn function(
    call: impl Fn(Vec<ModelEntry>) -> Result<Vec<ModelEntry>, String> + Send + Sync + 'static,
) -> ModelOverrides {
    ModelOverrides {
        models: BTreeMap::new(),
        function: Some(ModelsFunction::new(call)),
    }
}

#[test]
fn a_function_edits_the_merged_list_and_returns_the_list_to_use() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let catalog = catalog(function(move |mut list| {
        *record.lock().unwrap() = list.clone();
        for entry in &mut list {
            if let Some(window) = entry.fields.context_window {
                entry.fields.context_window = Some(window.min(200_000));
            }
        }
        list.retain(|entry| entry.id != "gpt-5.4-mini");
        list.push(ModelEntry {
            id: "gpt-5.4-extra".into(),
            fields: clamp(64_000),
        });
        Ok(list)
    }));
    catalog.set_served_slugs(P, vec!["gpt-5.4".into(), "gpt-5.4-mini".into()]);
    catalog.set_served_windows(P, [("gpt-5.4".to_string(), 372_000)].into());
    catalog.refresh_lua_layer(P);

    // The function saw the served list with the effective windows.
    let seen = seen.lock().unwrap().clone();
    let ids: Vec<_> = seen.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["gpt-5.4", "gpt-5.4-mini"]);
    assert_eq!(seen[0].fields.context_window, Some(372_000));
    assert_eq!(seen[1].fields.context_window, Some(400_000));

    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(200_000));
    assert_eq!(catalog.context_window(P, "gpt-5.4-extra"), Some(64_000));
    // The mini model was removed from the list and edited by no one.
    let mut menu = vec!["gpt-5.4".to_string(), "gpt-5.4-mini".to_string()];
    catalog.apply_menu(P, &mut menu);
    assert_eq!(menu, ["gpt-5.4", "gpt-5.4-extra"]);
    assert!(catalog.diagnostics().is_empty());
}

#[test]
fn a_function_that_changes_nothing_overrides_nothing() {
    let catalog = catalog(function(Ok));
    catalog.refresh_lua_layers();
    assert_eq!(catalog.lua_override(P, "gpt-5.4"), None);
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(1_050_000));
}

#[test]
fn a_function_error_keeps_the_list_and_records_a_diagnostic() {
    let catalog = catalog(function(|_| Err("boom".into())));
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(1_050_000));
    let before = catalog.list_models_for_provider(P).unwrap();
    assert!(before.contains(&"gpt-5.4".to_string()));
    let diagnostics = catalog.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(diagnostics[0].contains("boom"), "{diagnostics:?}");
    assert!(diagnostics[0].contains(P), "{diagnostics:?}");
    // A second failure of the same kind adds no second line.
    catalog.refresh_lua_layers();
    assert_eq!(catalog.diagnostics().len(), 1);
}

#[test]
fn a_failing_function_keeps_what_the_map_states() {
    let mut overrides = stated("gpt-5.4", clamp(272_000));
    overrides.function = Some(ModelsFunction::new(|_| Err("no".into())));
    let catalog = catalog(overrides);
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(272_000));
}

#[test]
fn effective_values_reach_pricing_vision_and_the_effort_policy() {
    let fields = ModelOverride {
        efforts: Some(vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ]),
        default_effort: Some(ReasoningEffort::Medium),
        thinking: Some(Thinking::Always),
        input_modalities: Some(vec!["text".into()]),
        pricing: Some(PriceOverride {
            input: Some(1.0),
            ..Default::default()
        }),
        ..Default::default()
    };
    let catalog = catalog(stated("gpt-5.4", fields));

    // The registry lists vision for this model; the user says text only.
    assert!(!catalog.supports_vision(P, "gpt-5.4"));
    assert!(!catalog.supports_vision(P, "gpt-5.4-mini"));
    assert!(
        super::merge::ModelCatalog::build(
            vec![provider(ModelOverrides::default())],
            &Registry::from_json_str(REGISTRY).unwrap(),
            ModelSelection::default(),
        )
        .supports_vision(P, "gpt-5.4")
    );

    // A flat plan reports no price, unless the user states one.
    assert_eq!(
        catalog.pricing(P, "gpt-5.4-mini"),
        ModelPricing::Subscription
    );
    match catalog.pricing(P, "gpt-5.4") {
        ModelPricing::PerToken { input, output, .. } => {
            assert_eq!(input, 1.0);
            assert_eq!(
                output, 15.0,
                "the field the user left out keeps the registry's"
            );
        }
        other => panic!("{other:?}"),
    }

    let policy = catalog.effort_policy(P, "gpt-5.4").unwrap();
    assert_eq!(policy.apply(ReasoningEffort::Max), ReasoningEffort::High);
    assert_eq!(policy.apply(ReasoningEffort::Off), ReasoningEffort::Low);
    assert_eq!(policy.default_effort, Some(ReasoningEffort::Medium));
    assert!(catalog.effort_policy(P, "gpt-5.4-mini").is_none());

    let info = catalog.effective_info(P, "gpt-5.4").unwrap();
    assert!(!info.supports_vision);
    assert_eq!(info.input_price_per_mtok, Some(1.0));
}

#[test]
fn a_model_only_the_user_names_still_has_values() {
    let catalog = catalog(stated("brand-new", clamp(50_000)));
    assert_eq!(catalog.context_window(P, "brand-new"), Some(50_000));
    assert_eq!(
        catalog.effective_info(P, "brand-new").unwrap().id,
        "brand-new"
    );
}

#[test]
fn a_map_entry_on_a_thin_provider_adds_to_the_registry_list_instead_of_replacing_it() {
    let catalog = catalog(stated("brand-new", clamp(50_000)));
    let cfg = catalog.get_provider(P).unwrap();
    assert!(
        cfg.models.contains(&"gpt-5.4".to_string()),
        "{:?}",
        cfg.models
    );
    assert!(cfg.models.contains(&"gpt-5.4-mini".to_string()));
    assert_eq!(cfg.models.last().map(String::as_str), Some("brand-new"));
    assert_eq!(
        catalog.provider_for_model("gpt-5.4-mini").as_deref(),
        Some(P)
    );
}

#[test]
fn a_failing_call_keeps_the_last_good_answer_and_a_good_call_clears_the_diagnostic() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let catalog = catalog(function(move |mut list| {
        match counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            1 => Err("timed out".into()),
            n => {
                let window = if n == 0 { 200_000 } else { 150_000 };
                for entry in &mut list {
                    entry.fields.context_window = Some(window);
                }
                Ok(list)
            }
        }
    }));
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(200_000));
    assert!(catalog.diagnostics().is_empty());

    // The second call fails: the first answer stays, and the diagnostic says so.
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(200_000));
    let diagnostics = catalog.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(diagnostics[0].contains("last good"), "{diagnostics:?}");

    // The third works: its answer replaces the old one and the line goes.
    catalog.refresh_lua_layers();
    assert_eq!(catalog.context_window(P, "gpt-5.4"), Some(150_000));
    assert!(catalog.diagnostics().is_empty());
}

#[test]
fn a_policy_provider_bounds_the_effort_of_every_request_it_sends() {
    use super::overrides::{EffortPolicy, EffortSource, PolicyProvider};
    use crate::ProviderRequest;
    use crate::testing::{ScriptedProvider, stop, text};

    struct Rules;
    impl EffortSource for Rules {
        fn policy(&self, provider: &str, model: &str) -> Option<EffortPolicy> {
            (provider == P && model == "gpt-5.4").then(|| EffortPolicy {
                efforts: Some(vec![ReasoningEffort::Low, ReasoningEffort::Medium]),
                effort_names: Some([(ReasoningEffort::Medium, "balanced".to_string())].into()),
                default_effort: None,
                thinking: None,
            })
        }
    }
    let inner = ScriptedProvider::streams(vec![
        vec![text("a"), stop(None)],
        vec![text("b"), stop(None)],
    ]);
    let wrapped = PolicyProvider::wrap(inner.clone(), P, Arc::new(Rules));
    let request = |model: &str| ProviderRequest {
        model: model.to_string(),
        reasoning_effort: ReasoningEffort::Max,
        effort_name: Some("stale".to_string()),
        ..Default::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        drop(wrapped.send(request("gpt-5.4")).await.unwrap());
        drop(wrapped.send(request("gpt-5.4-mini")).await.unwrap());
    });
    let sent = inner.requests();
    assert_eq!(sent[0].reasoning_effort, ReasoningEffort::Medium);
    assert_eq!(sent[0].effort_name.as_deref(), Some("balanced"));
    // A model with no rules is sent as asked.
    assert_eq!(sent[1].reasoning_effort, ReasoningEffort::Max);
    assert_eq!(sent[1].effort_name, None);
}

#[test]
fn a_policy_provider_stamps_each_request_with_its_models_transport() {
    use super::overrides::{EffortPolicy, EffortSource, PolicyProvider};
    use crate::testing::{ScriptedProvider, stop, text};
    use crate::{ProviderRequest, TransportLimits};

    // A session that switches model sends the next request under the new
    // model's name. The driver is the same one.
    struct Limits;
    impl EffortSource for Limits {
        fn policy(&self, _: &str, _: &str) -> Option<EffortPolicy> {
            None
        }
        fn transport(&self, provider: &str, model: &str) -> TransportLimits {
            assert_eq!(provider, P);
            match model {
                "slow-local" => TransportLimits {
                    max_retries: None,
                    max_retry_delay_secs: None,
                    stream_idle_timeout_secs: Some(1800),
                },
                "flaky-hosted" => TransportLimits {
                    max_retries: Some(6),
                    max_retry_delay_secs: None,
                    stream_idle_timeout_secs: None,
                },
                _ => TransportLimits::default(),
            }
        }
    }
    let inner = ScriptedProvider::streams(vec![vec![text("a"), stop(None)]]);
    let wrapped = PolicyProvider::wrap(inner.clone(), P, Arc::new(Limits));
    let request = |model: &str| ProviderRequest {
        model: model.to_string(),
        ..Default::default()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        for model in ["slow-local", "flaky-hosted", "slow-local", "plain"] {
            drop(wrapped.send(request(model)).await.unwrap());
        }
    });
    let sent: Vec<TransportLimits> = inner.requests().iter().map(|r| r.transport).collect();
    assert_eq!(sent[0].stream_idle_timeout_secs, Some(1800));
    assert_eq!(sent[0].max_retries, None);
    assert_eq!(sent[1].max_retries, Some(6));
    assert_eq!(sent[1].stream_idle_timeout_secs, None);
    assert_eq!(sent[2], sent[0]);
    assert!(sent[3].is_empty());
}
