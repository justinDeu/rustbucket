//! models.dev registry: fetch, cache, and offline fallback.
//!
//! The registry supplies *program-managed* model metadata (context windows,
//! pricing, capability flags). Per the config/data boundary, its cache lives
//! in the **cache dir** (`<cache_dir>/registry.json`, by default
//! `~/.cache/rustbucket`), never the user-authored config dir and not the data
//! dir: it is rebuilt from the network, so losing it costs nothing. The merge layer in [`merge`] layers this metadata
//! on top of the Lua-defined provider catalogue.
//!
//! Where to look comes from the caller as a [`ModelsSource`]. This module
//! reads no environment of its own.
//!
//! ## Refresh order (async, daemon startup — [`refresh_cache`])
//! 1. [`ModelsSource::path_override`] — an explicit local file, no network.
//! 2. Fresh cache (`<cache_dir>/registry.json`, age < [`CACHE_TTL_SECS`]).
//! 3. Fetch from `models.dev` (unless [`ModelsSource::fetch_enabled`] is off;
//!    URL overridable through [`ModelsSource::url`]), writing the cache.
//! 4. Stale cache (any age) as a fallback if the fetch fails.
//! 5. Bundled compile-time snapshot.
//!
//! The refresh builds no [`Registry`]: the process built its catalogue from
//! the sync load below, and only a fetched body is parsed, to check it
//! before it replaces the cache.
//!
//! ## Load order (sync, every process — [`load_cached_or_bundled`])
//! A non-blocking, network-free variant used by the merge layer while
//! constructing the catalogue: explicit path → cache file (any age) → bundled
//! snapshot. The async fetch runs only in the daemon and refreshes the cache
//! that this reads.

pub mod merge;
pub mod overrides;
#[cfg(test)]
mod overrides_tests;
pub mod types;

use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use types::Registry;

/// Default registry URL.
pub const DEFAULT_REGISTRY_URL: &str = "https://models.dev/api.json";

/// Cache filename under the cache dir.
pub const CACHE_FILENAME: &str = "registry.json";

/// Cache TTL (1 hour). A cache younger than this is used as-is; older triggers
/// a refetch (falling back to the stale copy if the network is unavailable).
pub const CACHE_TTL_SECS: u64 = 3600;

/// Bundled compile-time snapshot — a minimal subset of models.dev covering the
/// providers rustbucket ships with. The live registry supersedes it on fetch.
pub static BUNDLED_SNAPSHOT: &str = include_str!("bundled_snapshot.json");

/// Where the registry is read from and whether it may be fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelsSource {
    /// Holds the cache file.
    pub cache_dir: PathBuf,
    /// Read the registry from this local file and skip the network.
    pub path_override: Option<PathBuf>,
    /// Fetch from here in place of [`DEFAULT_REGISTRY_URL`].
    pub url: Option<String>,
    /// When off, never fetch: use the cache or the bundled snapshot only.
    pub fetch_enabled: bool,
}

/// Resolve the registry cache path under the cache dir.
pub fn cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(CACHE_FILENAME)
}

/// Where the next [`load_cached_or_bundled`] will find the registry after a
/// [`refresh_cache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refreshed {
    /// The explicit local file; nothing to refresh.
    PathOverride,
    /// The cache was fresh and whole; nothing fetched.
    FreshCache,
    /// A fetched registry of this many providers replaced the cache.
    Fetched { providers: usize },
    /// No fetch (disabled or failed); a stale cache stays.
    StaleCache,
    /// No fetch and no cache: the bundled snapshot.
    Bundled,
}

/// Refresh the registry cache from the network when it is stale or missing.
///
/// This is the daemon-startup entry point; it may perform a blocking-free async
/// HTTP fetch and write the cache. See the module docs for the full order.
pub async fn refresh_cache(source: &ModelsSource) -> Result<Refreshed> {
    // 1. Explicit local file — deterministic, no network.
    if let Some(path) = &source.path_override {
        if !path.exists() {
            return Err(anyhow!("the models file {} does not exist", path.display()));
        }
        tracing::info!(path = %path.display(), "registry read from explicit path");
        return Ok(Refreshed::PathOverride);
    }

    let cache = cache_path(&source.cache_dir);

    // 2. Fresh cache.
    if cache_is_fresh(&cache) {
        tracing::info!("registry cache is fresh");
        return Ok(Refreshed::FreshCache);
    }

    // 3. Fetch (unless disabled).
    if source.fetch_enabled {
        match fetch_and_cache(&cache, source.url.as_deref()).await {
            Ok(providers) => {
                tracing::info!("fetched and cached models.dev registry");
                return Ok(Refreshed::Fetched { providers });
            }
            Err(e) => tracing::warn!(error = %e, "registry fetch failed; falling back"),
        }
    } else {
        tracing::info!("registry fetch disabled");
    }

    // 4. Stale cache (any age).
    if is_whole_json(&cache) {
        tracing::info!("using stale registry cache as fallback");
        return Ok(Refreshed::StaleCache);
    }

    // 5. Bundled snapshot.
    tracing::info!("using bundled registry snapshot");
    Ok(Refreshed::Bundled)
}

/// Load the registry synchronously, without touching the network.
///
/// Used by the merge layer on every process (CLI and daemon) to build the
/// provider catalogue: explicit path → cache file (any age) → bundled
/// snapshot. Never fails — a corrupt cache falls through to the bundled copy.
pub fn load_cached_or_bundled(source: &ModelsSource) -> Registry {
    if let Some(path) = &source.path_override
        && let Ok(data) = std::fs::read_to_string(path)
    {
        if let Ok(registry) = Registry::from_json_str(&data) {
            return registry;
        }
        tracing::warn!(path = %path.display(), "the models file is unparseable JSON; using bundled snapshot");
    }

    let cache = cache_path(&source.cache_dir);
    if let Some(registry) = try_load_any_cache(&cache) {
        return registry;
    }

    // Bundled snapshot is compiled-in and always parses; unwrap is safe, but
    // fall back to an empty registry rather than panic if it somehow doesn't.
    Registry::from_json_str(BUNDLED_SNAPSHOT).unwrap_or_default()
}

/// Whether the cache is younger than the TTL and reads as whole JSON. A
/// cache cut short is refetched however young it is.
fn cache_is_fresh(cache_path: &Path) -> bool {
    let Some(age) = cache_age(cache_path) else {
        return false;
    };
    if age > Duration::from_secs(CACHE_TTL_SECS) {
        tracing::debug!("registry cache is stale ({}s)", age.as_secs());
        return false;
    }
    is_whole_json(cache_path)
}

/// Whether `path` holds one complete JSON document, checked without building
/// anything from it.
fn is_whole_json(path: &Path) -> bool {
    std::fs::read(path).is_ok_and(|data| {
        serde_json::from_slice::<serde::de::IgnoredAny>(&data)
            .inspect_err(|e| tracing::warn!(error = %e, "cached registry is corrupt; ignoring"))
            .is_ok()
    })
}

/// Read + parse the cache regardless of age.
fn try_load_any_cache(cache_path: &Path) -> Option<Registry> {
    if !cache_path.exists() {
        return None;
    }
    parse_cache(cache_path)
}

fn parse_cache(cache_path: &Path) -> Option<Registry> {
    let data = std::fs::read_to_string(cache_path).ok()?;
    match Registry::from_json_str(&data) {
        Ok(registry) => Some(registry),
        Err(e) => {
            tracing::warn!(error = %e, "cached registry is corrupt; ignoring");
            None
        }
    }
}

/// Age of `path`, or `None` if it doesn't exist / its mtime is unreadable.
fn cache_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let modified = modified.duration_since(UNIX_EPOCH).ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(now.saturating_sub(modified))
}

/// Fetch the registry from `url` (or the default) and write it to the cache.
/// Returns how many providers it lists.
async fn fetch_and_cache(cache_path: &Path, url: Option<&str>) -> Result<usize> {
    let url = url.unwrap_or(DEFAULT_REGISTRY_URL).to_string();

    tracing::info!(url = %url, "fetching models.dev registry");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let response = client.get(&url).send().await?;
    if !response.status().is_success() {
        return Err(anyhow!(
            "registry fetch returned HTTP {}",
            response.status()
        ));
    }

    let bytes = response.bytes().await?;
    // Parse before caching so we never persist a body we can't read back.
    let providers = serde_json::from_slice::<types::RegistryPayload>(&bytes)?
        .providers
        .len();

    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Written aside and renamed, so a reader never sees half a cache.
    let partial = cache_path.with_extension("json.partial");
    std::fs::write(&partial, &bytes)?;
    std::fs::rename(&partial, cache_path)?;

    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache under `cache_dir`, no override, fetching allowed.
    fn source(cache_dir: &Path) -> ModelsSource {
        ModelsSource {
            cache_dir: cache_dir.to_path_buf(),
            path_override: None,
            url: None,
            fetch_enabled: true,
        }
    }

    #[test]
    fn parse_bundled_snapshot() {
        let registry = Registry::from_json_str(BUNDLED_SNAPSHOT).unwrap();
        assert!(!registry.providers.is_empty());
        for required in ["anthropic", "openai", "zhipuai"] {
            assert!(
                registry.providers.contains_key(required),
                "bundled snapshot missing provider {required}"
            );
        }
    }

    #[test]
    fn cache_path_is_under_data_dir() {
        let p = cache_path(Path::new("/var/data/rustbucket"));
        assert_eq!(p, PathBuf::from("/var/data/rustbucket/registry.json"));
    }

    #[test]
    fn load_cached_or_bundled_prefers_fresh_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let json = r#"{ "cachedco": { "id": "cachedco", "models": {
            "cm": { "id": "cm", "name": "CM" } } } }"#;
        std::fs::write(cache_path(tmp.path()), json).unwrap();

        let registry = load_cached_or_bundled(&source(tmp.path()));
        assert!(registry.providers.contains_key("cachedco"));
    }

    #[test]
    fn load_cached_or_bundled_falls_back_to_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        // No cache file → bundled snapshot providers.
        let registry = load_cached_or_bundled(&source(tmp.path()));
        assert!(registry.providers.contains_key("anthropic"));
    }

    #[test]
    fn load_cached_or_bundled_ignores_corrupt_cache() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(cache_path(tmp.path()), "{ not json").unwrap();
        // Corrupt cache is skipped; bundled snapshot answers instead.
        let registry = load_cached_or_bundled(&source(tmp.path()));
        assert!(registry.providers.contains_key("openai"));
    }

    fn refresh(source: &ModelsSource) -> Result<Refreshed> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(refresh_cache(source))
    }

    /// A URL nothing listens on: a fetch fails at once.
    const DEAD_URL: &str = "http://127.0.0.1:9/api.json";

    #[test]
    fn refresh_with_env_path_never_fetches() {
        let tmp = tempfile::tempdir().unwrap();
        let json = r#"{ "myco": { "id": "myco", "models": {
            "mm": { "id": "mm", "name": "MM" } } } }"#;
        let file = tmp.path().join("custom.json");
        std::fs::write(&file, json).unwrap();

        let source = ModelsSource {
            path_override: Some(file),
            url: Some(DEAD_URL.into()),
            ..source(tmp.path())
        };
        assert_eq!(refresh(&source).unwrap(), Refreshed::PathOverride);
        assert!(
            load_cached_or_bundled(&source)
                .providers
                .contains_key("myco")
        );
    }

    #[test]
    fn refresh_disabled_keeps_a_stale_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let json = r#"{ "staleco": { "id": "staleco", "models": {
            "sm": { "id": "sm", "name": "SM" } } } }"#;
        let cache = cache_path(tmp.path());
        std::fs::write(&cache, json).unwrap();
        let old = SystemTime::now() - Duration::from_secs(CACHE_TTL_SECS + 60);
        std::fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let source = ModelsSource {
            fetch_enabled: false,
            ..source(tmp.path())
        };
        // Fetch is disabled and no fresh cache exists, so the stale cache wins.
        assert_eq!(refresh(&source).unwrap(), Refreshed::StaleCache);
        assert!(
            load_cached_or_bundled(&source)
                .providers
                .contains_key("staleco")
        );
    }

    #[test]
    fn refresh_leaves_a_fresh_cache_alone() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(cache_path(tmp.path()), r#"{ "freshco": { "models": {} } }"#).unwrap();
        let source = ModelsSource {
            url: Some(DEAD_URL.into()),
            ..source(tmp.path())
        };
        assert_eq!(refresh(&source).unwrap(), Refreshed::FreshCache);
    }

    #[test]
    fn refresh_refetches_a_young_cache_cut_short() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(cache_path(tmp.path()), r#"{ "cutco": { "models": "#).unwrap();
        let source = ModelsSource {
            url: Some(DEAD_URL.into()),
            ..source(tmp.path())
        };
        // The fetch was tried (and failed); the broken cache is no fallback.
        assert_eq!(refresh(&source).unwrap(), Refreshed::Bundled);
    }

    #[test]
    fn transparent_payload_reads_the_top_level_map() {
        let json = r#"{ "a": { "npm": "x", "models": { "m": { "limit": { "context": 5 } } } },
                        "b": { "env": ["B_KEY"], "unknown_field": [1, 2] } }"#;
        let registry = Registry::from_json_str(json).unwrap();
        assert_eq!(registry.providers.len(), 2);
        assert_eq!(registry.providers["a"].npm.as_deref(), Some("x"));
        assert_eq!(
            registry.get_model_info("a", "m").unwrap().context_window,
            Some(5)
        );
        assert_eq!(registry.providers["b"].env, vec!["B_KEY"]);
    }
}
