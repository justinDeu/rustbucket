//! Read the session's model picker without probing or contacting providers.
//! A fork reuses its parent's tool definitions, so check the caller as well.

use crate::Engine;
use rb_agent::agents::SpawnContext;
use rb_providers::models::{merge::ModelCatalog, overrides::Thinking};
use rb_schema::{model::ReasoningEffort, usage::ModelPricing};
use rb_tools::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};

const PAGE_SIZE: usize = 20;
const QUERY_LIMIT: usize = 256;

pub(super) struct ListModelsTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

impl ListModelsTool {
    pub(super) fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine,
            descriptor: ToolDescriptor {
                name: "list_models".into(),
                description:
                    "Resolve 'an X agent' by searching for X in the session's model menu. \
                    Use the exact provider and model for spawn with a separate task role. \
                    Returns catalog facts when known, including configured effort choices. \
                    No network requests. Missing fields are unknown. Use next_offset for more."
                        .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Case-insensitive substring of provider/model",
                            "maxLength": QUERY_LIMIT
                        },
                        "offset": { "type": "integer", "minimum": 0 }
                    },
                    "additionalProperties": false
                }),
                category: ToolCategory::Read,
                permission: ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: vec![],
                },
                concurrency: Concurrency::Shared,
            },
        }
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Search {
    query: String,
    offset: usize,
}

#[async_trait::async_trait]
impl Tool for ListModelsTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: Value, ctx: &ToolContext) -> ToolOutput {
        if !ctx.state.get::<SpawnContext>().is_some_and(|parent| {
            parent.depth == 0
                && !parent.fork
                && parent.can_spawn()
                && parent.session_id == ctx.session_id
        }) {
            return ToolOutput::error("list_models requires a lead session that can spawn agents");
        }
        if !input.is_object() {
            return ToolOutput::error("list_models expects an object");
        }
        let Ok(search) = serde_json::from_value::<Search>(input) else {
            return ToolOutput::error(
                "list_models takes an optional query string and non-negative integer offset",
            );
        };
        if search.query.chars().count() > QUERY_LIMIT {
            return ToolOutput::error(format!("query exceeds {QUERY_LIMIT} characters"));
        }
        let query = search.query.trim().to_lowercase();
        let Ok(matches) = matching(&self.engine, &ctx.session_id, &query).await else {
            return ToolOutput::error("Could not read the session's providers");
        };
        let catalog = self.engine.model_catalog();
        let total = matches.len();
        let models: Vec<_> = matches
            .into_iter()
            .skip(search.offset)
            .take(PAGE_SIZE)
            .map(|(provider, model)| describe(&catalog, &provider, &model))
            .collect();
        let next = search.offset + models.len();
        ToolOutput::ok(
            json!({
                "models": models, "total": total,
                "next_offset": (next < total).then_some(next)
            })
            .to_string(),
        )
    }
}

/// Both discovery and shorthand use the session's served, filtered menu.
async fn matching(
    engine: &Engine,
    session: &str,
    query: &str,
) -> anyhow::Result<BTreeSet<(String, String)>> {
    let registry = engine.providers_for_session(session).await?;
    let mut matches = BTreeSet::new();
    for provider in registry.iter().filter(|p| p.registered) {
        let Ok(list) = engine
            .providers
            .list_models_in(Some(&provider.name), Some(session), &registry)
            .await
        else {
            continue;
        };
        for model in list.models {
            if query.is_empty()
                || format!("{}/{model}", provider.name)
                    .to_lowercase()
                    .contains(query)
            {
                matches.insert((provider.name.clone(), model));
            }
        }
    }
    Ok(matches)
}

/// Resolve a bare model name only where it identifies one model. Exact
/// slugs win over family matches, including on a served-only menu.
/// Substring search alone would route "pro" to "prototype" or to every
/// model of a provider named "pro".
pub(super) async fn resolve_family(
    engine: &Engine,
    session: &str,
    name: &str,
) -> anyhow::Result<Option<(String, String)>> {
    if name.is_empty() || name.contains('/') || name.len() > QUERY_LIMIT {
        return Ok(None);
    }
    let query = name.to_lowercase();
    let matches = matching(engine, session, &query).await?;
    let exact = matches
        .iter()
        .any(|(_, model)| model.to_lowercase() == query);
    let mut candidates = matches.into_iter().filter(|(_, slug)| {
        let slug = slug.to_lowercase();
        if exact {
            return slug == query;
        }
        slug.match_indices(&query).any(|(at, _)| {
            !slug[..at].ends_with(char::is_alphanumeric)
                && !slug[at + query.len()..].starts_with(char::is_alphanumeric)
        })
    });
    let choice = candidates.next();
    anyhow::ensure!(
        candidates.next().is_none(),
        "several available models match {name:?}. Use list_models and ask which provider and model to use"
    );
    Ok(choice)
}

fn describe(catalog: &ModelCatalog, provider: &str, model: &str) -> Value {
    let mut row = json!({ "provider": provider, "model": model });
    if let Some(window) = catalog.context_window(provider, model) {
        row["context_window"] = json!(window);
    }
    // An override-only entry has synthetic defaults for tools and
    // reasoning. Never present those defaults as known capabilities.
    if let Some(info) = catalog.model_info(provider, model) {
        row["tools"] = json!(info.supports_tools);
        row["reasoning"] = json!(info.supports_reasoning);
    }
    let subscription = catalog.pricing(provider, model) == ModelPricing::Subscription;
    if subscription {
        row["billing"] = json!("subscription");
    }
    if let Some(info) = catalog.effective_info(provider, model) {
        if info.vision_known {
            row["vision"] = json!(info.supports_vision);
        }
        if let Some(output) = info.max_output_tokens {
            row["max_output_tokens"] = json!(output);
        }
        if !subscription {
            for (field, price) in [
                ("input", info.input_price_per_mtok),
                ("output", info.output_price_per_mtok),
                ("cache_read", info.cache_read_price_per_mtok),
                ("cache_write", info.cache_write_price_per_mtok),
            ] {
                if let Some(price) = price {
                    row["usd_per_million_tokens"][field] = json!(price);
                }
            }
        }
    }
    if let Some(policy) = catalog.effort_policy(provider, model) {
        if let Some(thinking) = policy.thinking {
            row["reasoning"] = json!(thinking != Thinking::Never);
        }
        if policy.efforts.is_some() || policy.thinking == Some(Thinking::Never) {
            let efforts: Vec<_> = ReasoningEffort::ALL
                .into_iter()
                .filter(|&level| policy.apply(level) == level)
                .collect();
            row["efforts"] = json!(efforts);
        }
        if let Some(default) = policy.default_effort {
            row["default_effort"] = json!(policy.apply(default));
        }
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{build_engine, fake_config_in};
    use rb_providers::{ModelList, ModelListing};

    fn setup(init: &str) -> (tempfile::TempDir, Arc<Engine>, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let config = fake_config_in(dir.path(), &[]);
        std::fs::write(dir.path().join("init.lua"), init).unwrap();
        let engine = Arc::new(build_engine(config).unwrap());
        let mut ctx = ToolContext::new(dir.path());
        ctx.session_id = "lead".into();
        ctx.state.insert(SpawnContext::top_level(
            "lead",
            ("mine", "demo"),
            "regular",
            Default::default(),
            2,
        ));
        (dir, engine, ctx)
    }

    #[tokio::test]
    async fn reports_custom_metadata_without_inventing_unknown_capabilities() {
        let (_dir, engine, ctx) = setup(
            r#"
            rb.providers.add {
              name = "mine", kind = "fake", default_model = "lab/demo",
              models = { ["lab/demo"] = {
                context_window = 61000, max_output_tokens = 4000,
                efforts = { "low", "high" }, default_effort = "low",
                thinking = "always", modalities = { input = { "text", "image" } },
                pricing = { input = 0.15, output = 1.9 },
              } }
            }
        "#,
        );
        let tool = ListModelsTool::new(engine);
        let result = tool.run(json!({ "query": " MINE/Lab " }), &ctx).await;
        let page: Value = serde_json::from_str(&result.into_result().unwrap()).unwrap();
        assert_eq!(
            page,
            json!({
                "total": 1, "next_offset": null,
                "models": [{
                    "provider": "mine", "model": "lab/demo",
                    "context_window": 61000, "max_output_tokens": 4000,
                    "efforts": ["low", "high"], "default_effort": "low",
                    "reasoning": true, "vision": true,
                    "usd_per_million_tokens": { "input": 0.15, "output": 1.9 }
                }]
            })
        );
    }

    #[tokio::test]
    async fn only_unique_model_names_in_the_served_menu_expand() {
        let (_dir, engine, ctx) = setup(
            r#"rb.providers.add { name = "mine", kind = "fake", default_model = "old",
                models = { "old" } }"#,
        );
        engine
            .providers
            .record_model_listing(
                "mine",
                false,
                ModelListing::Listed(ModelList {
                    slugs: ["lab/luna-2", "prototype", "sol-v1", "sol-v2", "altair-3"]
                        .map(String::from)
                        .to_vec(),
                    ..Default::default()
                }),
            )
            .await;
        for (query, expected) in [
            ("Luna", "lab/luna-2"),
            ("ALTAIR", "altair-3"),
            ("altair-3", "altair-3"),
        ] {
            assert_eq!(
                resolve_family(&engine, &ctx.session_id, query)
                    .await
                    .unwrap(),
                Some(("mine".into(), expected.into()))
            );
        }
        for unchanged in ["old", "proto", "mine", "lab/luna-2"] {
            assert!(
                resolve_family(&engine, &ctx.session_id, unchanged)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            resolve_family(&engine, &ctx.session_id, "Sol")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pages_only_registered_providers_and_honors_served_lists() {
        let (_dir, engine, ctx) = setup(
            r#"
            rb.providers.add { name = "mine", kind = "fake", default_model = "old",
                models = { "old" } }
        "#,
        );
        let slugs = (0..23).rev().map(|n| format!("new-{n:02}")).collect();
        engine
            .providers
            .record_model_listing(
                "mine",
                false,
                ModelListing::Listed(ModelList {
                    slugs,
                    ..Default::default()
                }),
            )
            .await;
        let tool = ListModelsTool::new(engine);
        let page = async |offset| {
            let result = tool.run(json!({ "offset": offset }), &ctx).await;
            serde_json::from_str::<Value>(&result.into_result().unwrap()).unwrap()
        };
        let first = page(0).await;
        assert_eq!(first["total"], 23);
        assert_eq!(first["models"].as_array().unwrap().len(), PAGE_SIZE);
        assert_eq!(
            first["models"][0],
            json!({ "provider": "mine", "model": "new-00" })
        );
        assert_eq!(first["next_offset"], PAGE_SIZE);
        let last = page(PAGE_SIZE).await;
        assert_eq!(last["models"].as_array().unwrap().len(), 3);
        assert_eq!(last["models"][0]["model"], "new-20");
        assert!(last["next_offset"].is_null());
        assert_eq!(page(usize::MAX).await["models"], json!([]));
        for input in [
            json!([]),
            json!({"offset": -1}),
            json!({"query": 2}),
            json!({"query": "a".repeat(QUERY_LIMIT + 1)}),
        ] {
            assert!(tool.run(input, &ctx).await.is_error);
        }
    }

    #[tokio::test]
    async fn only_a_lead_that_can_spawn_may_use_the_lookup() {
        let (dir, engine, mut ctx) = setup("");
        let init = dir.path().join("init.lua");
        let runtime = crate::SessionRuntime::new(&init, None).unwrap();
        let mut caller = ctx.state.get::<SpawnContext>().unwrap().clone();
        let offered = |caller: &SpawnContext, lead| {
            engine.session_tools(caller, &runtime.host, lead, &engine.tools())
        };
        let tools = offered(&caller, true);
        let tool = tools.get("list_models").unwrap();
        assert_eq!(tool.descriptor().permission.category, ToolCategory::Read);
        assert!(offered(&caller, false).get("list_models").is_none());
        std::fs::write(&init, "rb.tools.disable('spawn')").unwrap();
        let disabled = crate::SessionRuntime::new(&init, None).unwrap();
        assert!(
            engine
                .session_tools(&caller, &disabled.host, true, &engine.tools())
                .get("list_models")
                .is_none()
        );
        caller.remaining_depth = 0;
        assert!(offered(&caller, true).get("list_models").is_none());
        ctx.state.insert(caller.clone());
        assert!(tool.run(json!({}), &ctx).await.is_error);
        caller.remaining_depth = 1;
        caller.depth = 1;
        caller.fork = true;
        ctx.state.insert(caller);
        assert!(tool.run(json!({}), &ctx).await.is_error);
    }
}
