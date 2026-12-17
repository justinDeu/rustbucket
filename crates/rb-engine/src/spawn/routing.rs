//! User-owned model choices for fresh task agents. Forks inherit their
//! parent's request prefix and resumed sessions keep their saved model.
use anyhow::{Result, bail};
use rb_agent::agents::{ChildPlan, SpawnContext, SpawnRequest};
use rb_schema::config::{ModelOptions, ModelRoute};
use std::fmt::Write;

pub(crate) const MODES: &[(&str, &str)] = &[
    ("manual", "Delegate only when the user asks for subagents."),
    (
        "balanced",
        "Delegate independent work that saves time or keeps a large search out of context.",
    ),
    (
        "proactive",
        "Look for parallel investigations, independent edits and verification early.",
    ),
    (
        "orchestrator",
        "Split substantial work among agents. Coordinate, integrate and verify their results.",
    ),
];

const TIERS: [&str; 3] = ["small", "medium", "large"];

fn alias<'a>(options: &'a ModelOptions, name: &str) -> Result<Option<&'a ModelRoute>> {
    let route = options.aliases.get(name);
    if route.is_none() && !TIERS.contains(&name) {
        bail!(
            "unknown model alias @{name}. Check the aliases in /settings or use an exact provider and model"
        );
    }
    Ok(route)
}

/// Return whether the caller should still infer a provider for a bare slug.
/// A separate provider always makes the model a literal (even with slashes).
pub(crate) fn apply(
    options: &ModelOptions,
    parent: &SpawnContext,
    request: &SpawnRequest,
    plan: &mut ChildPlan,
) -> Result<bool> {
    if plan.is_fork() {
        return Ok(false);
    }
    let role = options.agents.get(&plan.agent.name);
    let definition = &plan.agent.model;
    let explicit = request.model_override.as_deref();
    let tier = explicit
        .and_then(|s| s.strip_prefix("auto:"))
        .filter(|_| request.provider_override.is_none());
    if let Some(name) = tier
        && (options.child.model.as_deref() != Some("auto") || !TIERS.contains(&name))
    {
        bail!("automatic routing requires auto in /settings and a small, medium or large tier");
    }

    if tier.is_some() {
        // authorize_spawn initially treated the tier hint as a literal slug.
        // Restore the baseline for pinned agents or a skipped foreign tier.
        plan.model
            .clone_from(definition.name.as_ref().unwrap_or(&parent.model));
    }
    let mut selected = None;
    let mut infer = false;
    let mut explicit_effort = None;
    if request.provider_override.is_some() {
        // authorize_spawn resolved the explicit provider and any literal model.
    } else if let Some(name) = explicit.and_then(|s| s.strip_prefix('@')) {
        let choice = alias(options, name)?
            .ok_or_else(|| anyhow::anyhow!("model alias @{name} has not been configured"))?;
        selected = Some(choice.model.as_deref().unwrap_or("inherit"));
        explicit_effort = choice.effort;
    } else if explicit.is_some() && tier.is_none() {
        infer = true;
    } else if let Some(model) = role.and_then(|r| r.model.as_deref()) {
        selected = Some(model);
    } else if definition.provider.is_none() && definition.name.is_none() {
        selected = match options.child.model.as_deref() {
            Some("auto") => {
                let route = tier.and_then(|t| options.aliases.get(t));
                let foreign = route
                    .and_then(|r| r.model.as_deref())
                    .and_then(|m| m.split_once('/'))
                    .is_some_and(|(p, _)| p != parent.provider);
                if foreign && !options.cross_provider {
                    None
                } else {
                    tier
                }
            }
            other => other,
        };
    }
    let mut alias_effort = None;
    if let Some(mut target) = selected {
        if target != "inherit" && !target.contains('/') {
            let route = alias(options, target)?;
            target = route.and_then(|r| r.model.as_deref()).unwrap_or("inherit");
            alias_effort = route.and_then(|r| r.effort);
        }
        if let Some((provider, model)) = target.split_once('/') {
            plan.provider = provider.to_owned();
            plan.model = model.to_owned();
        } else {
            plan.provider.clone_from(&parent.provider);
            plan.model.clone_from(&parent.model);
        }
    }
    plan.effort = request
        .effort
        .or(explicit_effort)
        .or_else(|| role.and_then(|r| r.effort))
        .or(definition.reasoning_effort)
        .or(alias_effort)
        .or(options.child.effort)
        .or(parent.effort);
    Ok(infer)
}

pub(super) fn guidance(options: &ModelOptions, lead: bool) -> String {
    let mut text = String::new();
    if let Some((_, help)) = MODES.iter().find(|(name, _)| *name == options.delegation) {
        let _ = write!(text, "\n\n{help}");
    }
    text.push_str(
        " Omit provider, model and effort to use configured defaults. Honor explicit user choices.",
    );
    if lead {
        text.push_str(" For 'start an X agent', search list_models for X even if no profile has that name. Put a registered task role in agent and the exact provider and model in their own fields. Ask if ambiguous or unavailable.");
    }
    if options.child.model.as_deref() == Some("auto") {
        text.push_str(" For automatic task routing set model to auto:small for bounded lookups, auto:medium for routine implementation or auto:large for complex reasoning. Unset tiers inherit.");
        if !options.cross_provider {
            text.push_str(" Automatic tiers on another provider inherit instead.");
        }
    }
    if !options.aliases.is_empty() {
        text.push_str(" User aliases (pass @name only on explicit request):");
        for (name, route) in &options.aliases {
            let _ = write!(
                text,
                " @{name}={}",
                route.model.as_deref().unwrap_or("inherit")
            );
            if let Some(level) = route.effort {
                let _ = write!(text, " ({level})");
            }
        }
    }
    text
}
