//! Pure model and transport declarations shared by both hosts.
use crate::config::ConfigCollector;
use rb_schema::config::{ModelOptions, ModelRegistryOptions, TransportOptions};
use rb_schema::model::ReasoningEffort;

pub fn defaults() -> ModelOptions {
    ModelOptions {
        aliases: Default::default(),
        agents: Default::default(),
        child: Default::default(),
        cross_provider: false,
        delegation: "balanced".into(),
        provider: "openai-chatgpt".into(),
        default: None,
        small: None,
        reasoning_effort: "medium".into(),
        max_output_tokens: None,
        registry: ModelRegistryOptions {
            path: None,
            url: None,
            fetch: true,
        },
    }
}

/// Collection defaults are not overrides: hosts must replay explicit patches.
pub fn register_model_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register("models", defaults(), |v| {
        for name in [
            Some(v.provider.as_str()),
            v.default.as_deref(),
            v.small.as_deref(),
            v.registry.path.as_deref(),
            v.registry.url.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if name.trim().is_empty() {
                return Err("model identifiers and registry locations must not be empty".into());
            }
        }
        if ReasoningEffort::parse(&v.reasoning_effort).is_none() {
            return Err("invalid reasoning_effort".into());
        }
        if !matches!(
            v.delegation.as_str(),
            "manual" | "balanced" | "proactive" | "orchestrator"
        ) {
            return Err("delegation must be manual, balanced, proactive or orchestrator".into());
        }
        let name_ok = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        };
        for (name, alias) in &v.aliases {
            if !name_ok(name) || matches!(name.as_str(), "auto" | "inherit") {
                return Err(format!("invalid model alias {name:?}"));
            }
            check_model(alias.model.as_deref(), false, false)?;
        }
        for route in v.agents.values() {
            check_model(route.model.as_deref(), true, false)?;
        }
        check_model(v.child.model.as_deref(), true, true)?;
        if v.max_output_tokens == Some(0) {
            return Err("max_output_tokens must be positive".into());
        }
        Ok(())
    })?;
    collector.register(
        "transport",
        TransportOptions {
            max_retries: 3,
            max_retry_delay_secs: None,
            stream_idle_timeout_secs: 600,
        },
        |_| Ok(()),
    )
}

fn check_model(model: Option<&str>, aliases: bool, auto: bool) -> Result<(), String> {
    let Some(model) = model else { return Ok(()) };
    let valid = match model {
        "inherit" => true,
        "auto" => auto,
        _ => match model.split_once('/') {
            Some((provider, name)) => {
                !provider.is_empty() && !name.is_empty() && !model.chars().any(char::is_whitespace)
            }
            None => {
                aliases
                    && !model.is_empty()
                    && model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            }
        },
    };
    if !valid || model.chars().any(char::is_control) {
        return Err(format!(
            "invalid model route {model:?}, expected provider/model or inherit"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};
    #[test]
    fn strict_model_transport_schemas() {
        for (patch, valid) in [
            (
                "rb.opt.models = { small = 'test/small', registry = {fetch=false} }; rb.opt.transport={max_retries=0,stream_idle_timeout_secs=0}",
                true,
            ),
            ("rb.opt.models={registry={secret='no'}}", false),
            ("rb.opt.models={reasoning_effort='typo'}", false),
            ("rb.opt.models={max_output_tokens=0}", false),
            (
                "rb.opt.models={aliases={small={model='test/org/name',effort='low'}},child={model='auto'},agents={explore={model='small'}}}",
                true,
            ),
            ("rb.opt.models={aliases={small={model='other'}}}", false),
            ("rb.opt.models={aliases={inherit={effort='high'}}}", false),
            ("rb.opt.models={child={effort='huge'}}", false),
            ("rb.opt.models={delegation='never'}", false),
            ("rb.opt.models={provider=''}", false),
            ("rb.opt.transport={max_retries=-1}", false),
            ("rb.opt.transport={stream_idle_timeout_secs='30'}", false),
        ] {
            let mut c = ConfigCollector::default();
            register_model_options(&mut c).unwrap();
            let result = c.collect(
                &mlua::Lua::new(),
                patch,
                ConfigOrigin {
                    authority: ConfigAuthority::User,
                    layer: "user".into(),
                    source: "test".into(),
                },
            );
            assert_eq!(result.is_ok(), valid, "{patch}");
        }
    }
}
