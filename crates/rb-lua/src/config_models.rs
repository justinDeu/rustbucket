//! Pure model and transport declarations shared by both hosts.
use crate::config::ConfigCollector;
use rb_schema::config::{ModelOptions, ModelRegistryOptions, TransportOptions};
use rb_schema::model::ReasoningEffort;

/// Collection defaults are not overrides: hosts must replay explicit patches.
pub fn register_model_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register(
        "models",
        ModelOptions {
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
        },
        |v| {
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
            if v.max_output_tokens == Some(0) {
                return Err("max_output_tokens must be positive".into());
            }
            Ok(())
        },
    )?;
    collector.register(
        "transport",
        TransportOptions {
            max_retries: 3,
            stream_idle_timeout_secs: 600,
        },
        |_| Ok(()),
    )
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
