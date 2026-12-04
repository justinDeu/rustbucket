//! ChatGPT/Codex served-model-list client.
//!
//! The ChatGPT subscription backend serves a plan-specific set of models that
//! no static prefix/suffix rule can express: bare `gpt-5.4` is served while
//! `gpt-5.1-codex` is not, and the list changes as OpenAI ships models. The
//! codex CLI reads this list from `https://chatgpt.com/backend-api/codex/models`
//! and caches it in `~/.codex/models_cache.json`; this module fetches the same
//! endpoint with the daemon's stored OAuth token so the picker offers exactly
//! what the account's plan accepts (issue #89).
//!
//! The endpoint returns `{ "models": [ { "slug": ..., "visibility": ... }, ...
//! ] }`. Only entries the backend marks visible (`visibility == "list"`) reach
//! the picker; hidden internal entries such as `codex-auto-review`
//! (`visibility == "hide"`) are dropped. The `fetched_at`/`etag`/`client_version`
//! wrapper the codex CLI writes to its cache file is client-side bookkeeping,
//! not part of the response body.
//!
//! All callers treat failure as soft: on any error the live cache is left
//! untouched and the static [`crate::config::RegistryFilter`]
//! fallback stays in effect. The OAuth access token is never printed or logged.

use anyhow::Result;
use reqwest_middleware::ClientWithMiddleware;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Codex-client version advertised to the served-model endpoint via the
/// required `client_version` query parameter.
///
/// Non-obvious and load-bearing: the endpoint 400s ("Field required:
/// query.client_version") without it, and — worse — it *gates the model list
/// on the value*. A too-low version returns HTTP 200 with an empty `models`
/// array, which the caller treats as "keep the fallback"; that silent
/// degradation is what hid the wrong context window (issue #96). This must
/// stay at or above the codex CLI release that serves the full plan list
/// (observed: versions older than an entry's `minimal_client_version` omit
/// that model; this tracks the current official Codex release).
const CODEX_CLIENT_VERSION: &str = "0.162.1";

/// On-disk cache of the served-model metadata, in the cache dir alongside
/// `registry.json` (never a config file; it is rebuilt from the backend). Keyed by provider name so a restart restores the
/// real served context windows before the first live refresh completes.
const SERVED_CACHE_FILENAME: &str = "codex_models.json";

/// One served model as the ChatGPT/Codex backend describes it. The context
/// fields are optional: the backend omits them for some entries and older
/// caches predate them, so absence must never break parsing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedModel {
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_context_window_percent: Option<u8>,
    /// The `reasoning.effort` values the model accepts
    /// (`supported_reasoning_levels[].effort`), in backend order. Empty when
    /// the backend sent none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    /// `supports_reasoning_summary_parameter`: whether the model accepts
    /// `reasoning.summary`. `None` when the backend did not say, which the
    /// codex CLI reads as yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_summaries: Option<bool>,
    /// `default_verbosity`, kept only when `support_verbosity` is true: the
    /// `text.verbosity` the codex CLI sends for the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
}

/// The served entry for `slug` under any provider in the cache.
pub fn find_served_model(cache_dir: &Path, slug: &str) -> Option<ServedModel> {
    load_served_cache(cache_dir)
        .into_values()
        .flatten()
        .find(|model| model.slug == slug)
}

/// Path to the served-model cache under the cache dir.
pub fn served_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(SERVED_CACHE_FILENAME)
}

/// Load the persisted served-model cache (provider -> served models). Missing
/// or unparseable files yield an empty map, so a corrupt cache never blocks
/// startup — the next live refresh rewrites it.
pub fn load_served_cache(cache_dir: &Path) -> HashMap<String, Vec<ServedModel>> {
    match std::fs::read(served_cache_path(cache_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Persist the served-model list for one provider, merging into any existing
/// per-provider entries. Read-modify-write is fine here: refreshes are rare
/// (session open / provider switch), not hot-path.
pub fn save_served_cache(cache_dir: &Path, provider: &str, models: &[ServedModel]) -> Result<()> {
    let mut all = load_served_cache(cache_dir);
    all.insert(provider.to_string(), models.to_vec());
    let bytes = serde_json::to_vec_pretty(&all)?;
    let path = served_cache_path(cache_dir);
    // Sibling temp + rename so a crash mid-write never leaves a torn file
    // (same pattern as config/registration.rs; a reader sees old or new).
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::create_dir_all(cache_dir)?;
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The served context windows for a provider's models (slug -> tokens),
/// dropping entries the backend serves without a `context_window`.
pub fn served_context_windows(models: &[ServedModel]) -> HashMap<String, u32> {
    models
        .iter()
        .filter_map(|m| Some((m.slug.clone(), m.context_window?)))
        .collect()
}

/// Fetch the models the ChatGPT/Codex backend under `base_url` currently
/// serves for this account. `client` is reused from the provider (retry
/// middleware included) and `headers` carry the account's credential. Returns the visible models, slug plus served context metadata,
/// in backend order. Errors (network, non-2xx, unparseable body) propagate so
/// the caller can fail soft and keep the static fallback.
pub async fn fetch(
    client: &ClientWithMiddleware,
    base_url: &str,
    headers: reqwest::header::HeaderMap,
) -> Result<Vec<ServedModel>> {
    tracing::info!("fetching ChatGPT/Codex served model list");
    let url = format!("{base_url}/codex/models");
    // The headers carry the OAuth JWT access token. They must never be logged.
    let response = client
        .get(&url)
        // Required query param, see CODEX_CLIENT_VERSION. Without it the
        // endpoint 400s. With a stale value it returns an empty list.
        .query(&[("client_version", CODEX_CLIENT_VERSION)])
        .headers(headers)
        .header("accept", "application/json")
        .send()
        .await?
        .error_for_status()?;

    let body: Value = response.json().await?;
    let models = parse_codex_models(&body);
    tracing::info!(
        count = models.len(),
        "parsed ChatGPT/Codex served model list"
    );
    Ok(models)
}

/// Parse a codex `models` response body into the served models. Pure (no I/O)
/// so it can be unit-tested against fixtures. Keeps only entries the backend
/// marks visible and drops any without a usable `slug`; captures the optional
/// per-model context-window fields when present.
pub fn parse_codex_models(body: &Value) -> Vec<ServedModel> {
    let Some(models) = body.get("models").and_then(|m| m.as_array()) else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|m| is_listable(m))
        .filter_map(served_model)
        .collect()
}

/// Build a [`ServedModel`] from one backend entry, or `None` when it has no
/// usable `slug`. The context fields are optional and tolerated as absent.
fn served_model(model: &Value) -> Option<ServedModel> {
    let slug = model
        .get("slug")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some(ServedModel {
        slug: slug.to_owned(),
        context_window: field_u32(model, "context_window"),
        max_context_window: field_u32(model, "max_context_window"),
        effective_context_window_percent: field_u8(model, "effective_context_window_percent"),
        reasoning_levels: model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| level.get("effort").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        reasoning_summaries: model
            .get("supports_reasoning_summary_parameter")
            .and_then(Value::as_bool),
        verbosity: model
            .get("default_verbosity")
            .and_then(Value::as_str)
            .filter(|_| model.get("support_verbosity").and_then(Value::as_bool) == Some(true))
            .map(str::to_owned),
    })
}

/// Read an optional non-negative integer field as `u32`, saturating rather
/// than wrapping so an out-of-range value never becomes a small bogus limit.
fn field_u32(model: &Value, key: &str) -> Option<u32> {
    model
        .get(key)
        .and_then(Value::as_u64)
        .map(|n| n.min(u32::MAX as u64) as u32)
}

/// Read an optional percentage field (0..=100) as `u8`.
fn field_u8(model: &Value, key: &str) -> Option<u8> {
    model
        .get(key)
        .and_then(Value::as_u64)
        .map(|n| n.min(u8::MAX as u64) as u8)
}

/// The served slugs in backend order (convenience for callers that only need
/// the model-id list, e.g. the picker cache).
pub fn served_slugs(models: &[ServedModel]) -> Vec<String> {
    models.iter().map(|m| m.slug.clone()).collect()
}

/// Whether a model entry should be offered in the picker. The backend uses
/// `visibility` to hide internal entries (e.g. `codex-auto-review` →
/// `"hide"`); only `"list"` is shown. An entry missing the field is kept so a
/// schema change never silently empties the list.
fn is_listable(model: &Value) -> bool {
    match model.get("visibility").and_then(|v| v.as_str()) {
        Some("list") => true,
        Some(_) => false,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A response shaped like the real endpoint (mirrors the fields the codex
    /// CLI writes to `models_cache.json`). The visible entries must come back
    /// in order; the hidden internal entry must be dropped. `gpt-5.6-sol`
    /// carries the served context window that undercuts the registry figure
    /// (issue #96); `gpt-5.4` omits the context fields to exercise absence.
    fn served_response() -> Value {
        json!({
            "models": [
                { "slug": "gpt-5.6-sol", "display_name": "GPT-5.6-Sol",
                  "visibility": "list", "supported_in_api": true,
                  "context_window": 372000, "max_context_window": 372000,
                  "effective_context_window_percent": 95,
                  "default_reasoning_level": "medium",
                  "supported_reasoning_levels": [
                    { "effort": "low", "description": "Fast responses" },
                    { "effort": "medium", "description": "Balanced" },
                    { "effort": "high", "description": "Deep reasoning" },
                    { "effort": "xhigh", "description": "Extra deep" }
                  ],
                  "supports_reasoning_summary_parameter": true },
                { "slug": "gpt-5.6-terra", "display_name": "GPT-5.6-Terra",
                  "visibility": "list", "supported_in_api": true,
                  "context_window": 372000, "max_context_window": 372000,
                  "effective_context_window_percent": 95 },
                { "slug": "gpt-5.6-luna", "display_name": "GPT-5.6-Luna",
                  "visibility": "list", "supported_in_api": true },
                { "slug": "gpt-5.5", "display_name": "GPT-5.5",
                  "visibility": "list", "supported_in_api": true },
                // No context fields — must parse with all three as None.
                { "slug": "gpt-5.4", "display_name": "GPT-5.4",
                  "visibility": "list", "supported_in_api": true },
                { "slug": "gpt-5.4-mini", "display_name": "GPT-5.4 mini",
                  "visibility": "list", "supported_in_api": true },
                // Served in the picker even though it is not exposed over the
                // plain API (supported_in_api == false).
                { "slug": "gpt-5.3-codex-spark", "display_name": "GPT-5.3 Codex Spark",
                  "visibility": "list", "supported_in_api": false },
                // Internal entry the backend hides from the picker.
                { "slug": "codex-auto-review", "display_name": "Codex Auto Review",
                  "visibility": "hide", "supported_in_api": true }
            ]
        })
    }

    #[test]
    fn parses_served_slugs_in_order_and_drops_hidden() {
        let slugs = served_slugs(&parse_codex_models(&served_response()));
        assert_eq!(
            slugs,
            vec![
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
                "gpt-5.5",
                "gpt-5.4",
                "gpt-5.4-mini",
                "gpt-5.3-codex-spark",
            ]
        );
        assert!(
            !slugs.iter().any(|m| m == "codex-auto-review"),
            "hidden internal entries must not reach the picker"
        );
    }

    #[test]
    fn captures_context_fields_when_present() {
        let models = parse_codex_models(&served_response());
        let sol = models.iter().find(|m| m.slug == "gpt-5.6-sol").unwrap();
        assert_eq!(sol.context_window, Some(372_000));
        assert_eq!(sol.max_context_window, Some(372_000));
        assert_eq!(sol.effective_context_window_percent, Some(95));
    }

    #[test]
    fn captures_reasoning_levels_and_summary_support() {
        let models = parse_codex_models(&served_response());
        let sol = models.iter().find(|m| m.slug == "gpt-5.6-sol").unwrap();
        assert_eq!(sol.reasoning_levels, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(sol.reasoning_summaries, Some(true));
        let gpt54 = models.iter().find(|m| m.slug == "gpt-5.4").unwrap();
        assert!(gpt54.reasoning_levels.is_empty());
        assert_eq!(gpt54.reasoning_summaries, None);
    }

    #[test]
    fn find_served_model_looks_in_every_provider() {
        let dir = tempfile::tempdir().unwrap();
        let models = parse_codex_models(&served_response());
        save_served_cache(dir.path(), "openai-chatgpt", &models).unwrap();
        let found = find_served_model(dir.path(), "gpt-5.6-sol").expect("cached");
        assert_eq!(found.reasoning_levels.len(), 4);
        assert!(find_served_model(dir.path(), "gpt-9").is_none());
    }

    #[test]
    fn context_fields_absent_parse_as_none() {
        let models = parse_codex_models(&served_response());
        let gpt54 = models.iter().find(|m| m.slug == "gpt-5.4").unwrap();
        assert_eq!(gpt54.context_window, None);
        assert_eq!(gpt54.max_context_window, None);
        assert_eq!(gpt54.effective_context_window_percent, None);
    }

    #[test]
    fn served_context_windows_keeps_only_entries_with_a_window() {
        let windows = served_context_windows(&parse_codex_models(&served_response()));
        assert_eq!(windows.get("gpt-5.6-sol"), Some(&372_000));
        // gpt-5.4 has no served window: it must not appear as an override, so
        // the registry limit stays in effect for it.
        assert!(!windows.contains_key("gpt-5.4"));
    }

    #[test]
    fn served_cache_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let models = parse_codex_models(&served_response());
        save_served_cache(dir.path(), "openai-chatgpt", &models).unwrap();
        let loaded = load_served_cache(dir.path());
        assert_eq!(loaded.get("openai-chatgpt"), Some(&models));
    }

    #[test]
    fn entry_missing_visibility_is_kept() {
        // Schema resilience: an entry that omits `visibility` is still offered
        // rather than silently dropped.
        let body = json!({ "models": [ { "slug": "gpt-5.9-nova" } ] });
        assert_eq!(
            served_slugs(&parse_codex_models(&body)),
            vec!["gpt-5.9-nova"]
        );
    }

    #[test]
    fn entry_missing_slug_is_skipped() {
        let body = json!({
            "models": [
                { "display_name": "no slug", "visibility": "list" },
                { "slug": "", "visibility": "list" },
                { "slug": "gpt-5.4", "visibility": "list" }
            ]
        });
        assert_eq!(served_slugs(&parse_codex_models(&body)), vec!["gpt-5.4"]);
    }

    #[test]
    fn missing_or_malformed_models_key_yields_empty() {
        assert!(parse_codex_models(&json!({})).is_empty());
        assert!(parse_codex_models(&json!({ "models": "nope" })).is_empty());
        assert!(parse_codex_models(&json!({ "models": [] })).is_empty());
    }
}
