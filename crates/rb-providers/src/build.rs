//! Build a live provider from a resolved provider list.

use crate::config::{ProviderConfig, register_hint};
use crate::credential::{CredentialCache, CredentialContext};
use crate::kinds::{HttpOptions, ProviderKinds};
use crate::{Provider, RetryingProvider};
use anyhow::{Result, anyhow};
use std::sync::Arc;

/// What every driver needs besides its provider entry.
#[derive(Clone, Debug)]
pub struct BuildOptions {
    /// Where OAuth records live, and the values environment variables fall
    /// back to.
    pub credentials: CredentialContext,
    /// The sources already built, so that building a provider again does not
    /// run its helper command or refresh its token again.
    pub sources: Arc<CredentialCache>,
    pub http: HttpOptions,
}

/// Build a live [`Provider`] for `name`/`model` from an already-resolved
/// provider `registry`.
///
/// This is the single choke point for constructing a provider, so it enforces
/// the registration gate (issue #82/#83): an unknown entry or an unregistered
/// catalog entry is never built, closing the bypass class (e.g. spawn
/// model-inference or dictation refine naming an unregistered provider). It
/// gives the entry its credential source, asks the entry's kind in `kinds`
/// for the driver and wraps the result in [`RetryingProvider`].
pub fn build_provider(
    kinds: &ProviderKinds,
    registry: &[ProviderConfig],
    name: &str,
    model: &str,
    opts: &BuildOptions,
) -> Result<Arc<dyn Provider>> {
    let cfg = registry
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| anyhow!("unknown provider: {}", name))?;

    if !cfg.registered {
        return Err(anyhow!(
            "provider '{name}' is not registered. Open /providers to register it \
             (or add {} to your init.lua).",
            register_hint(name)
        ));
    }

    // The driver takes its model from the entry.
    let mut spec = cfg.clone();
    if !model.is_empty() {
        spec.default_model = model.to_string();
    }

    let creds = opts.sources.source(&spec, &opts.credentials, &opts.http);
    let provider = kinds.build(&spec, creds, &opts.http)?;
    // Every driver gets the same retry behavior: transient failures before
    // the first content are sent again, with backoff.
    Ok(Arc::new(RetryingProvider::new(
        provider,
        opts.http.retry_policy(),
    )))
}
