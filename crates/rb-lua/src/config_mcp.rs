//! Shared, side-effect-free validation of the supported MCP runtime slice.
use rb_schema::config::{ConfigAuthority, McpOptions, McpServeOptions};

use crate::config::ConfigCollector;

pub type RuntimeOptions = McpOptions<Option<rb_schema::config_mcp::ServerDeclaration>>;

/// The scalar defaults formerly owned by the engine's McpConfig. Both hosts
/// must validate against the same values without linking UI to the engine.
pub fn defaults() -> RuntimeOptions {
    RuntimeOptions {
        startup_timeout_ms: 30_000,
        call_idle_timeout_ms: 300_000,
        connect_wait_ms: 5_000,
        name_cap: 64,
        serve: McpServeOptions { tools: None },
        servers: Default::default(),
    }
}

pub fn register(collector: &mut ConfigCollector, defaults: RuntimeOptions) -> Result<(), String> {
    collector.register_with_origin("mcp", defaults, |options, origin| {
        if !matches!(origin.authority, ConfigAuthority::Host | ConfigAuthority::User) {
            return Err("mcp runtime options are user-only; project configuration cannot change daemon/security options".into());
        }
        if !(32..=128).contains(&options.name_cap) {
            return Err("mcp.name_cap must be between 32 and 128".into());
        }
        if options.serve.tools.as_ref().is_some_and(|tools| tools.iter().any(|name| name.trim().is_empty())) {
            return Err("mcp.serve.tools must contain nonempty tool names".into());
        }
        for (name, server) in &options.servers {
            if !(1..=32).contains(&name.len()) || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err("MCP server names must be 1 to 32 letters, digits, '_' or '-'".into());
            }
            if let Some(server) = server { server.validate()?; }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::ConfigOrigin;

    fn collect(
        source: &str,
        authority: ConfigAuthority,
    ) -> Result<crate::config::CollectedConfig, mlua::Error> {
        let mut collector = ConfigCollector::default();
        register(&mut collector, defaults()).unwrap();
        collector.collect(
            &mlua::Lua::new(),
            source,
            ConfigOrigin {
                authority,
                layer: "test".into(),
                source: "test".into(),
            },
        )
    }

    #[test]
    fn mcp_strict_validation_and_authority() {
        for patch in [
            "{startup_timeout_ms=-1}",
            "{call_idle_timeout_ms=1.5}",
            "{connect_wait_ms='10'}",
            "{name_cap=31}",
            "{name_cap=129}",
            "{serve={tools={'ok', false}}}",
            "{serve={typo=true}}",
            "{startup_timeout_ms=rb.json.null}",
            "{typo=true}",
        ] {
            assert!(
                collect(&format!("rb.opt.mcp = {patch}"), ConfigAuthority::User).is_err(),
                "{patch}"
            );
        }
        let error = collect("rb.opt.mcp = {servers={db={}}}", ConfigAuthority::User)
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("exactly one nonempty command or url"),
            "{error}"
        );
        assert!(
            collect(
                "rb.opt.mcp = {serve={tools=rb.json.null}}",
                ConfigAuthority::Project
            )
            .is_err()
        );
        assert!(collect("rb.opt.mcp = {connect_wait_ms=0}", ConfigAuthority::Project).is_err());
    }

    #[test]
    fn server_declarations_replace_whole_and_unset_masks_a_name() {
        let collected = collect(
            r#"
            rb.opt.mcp = {servers={db={command='old', args={'old'}, env={MODE='old'}}}}
            rb.opt.mcp = {servers={db={url='https://example.test/mcp'}}}
        "#,
            ConfigAuthority::User,
        )
        .unwrap();
        assert_eq!(
            collected.effective["mcp"]["servers"]["db"],
            serde_json::json!({"url":"https://example.test/mcp"})
        );
        let collected = collect(
            r#"
            rb.opt.mcp = {servers={db={command='old'}}}
            rb.opt.mcp = {servers={db=rb.json.null}}
        "#,
            ConfigAuthority::User,
        )
        .unwrap();
        assert!(collected.effective["mcp"]["servers"]["db"].is_null());
        for entry in [
            "{}",
            "{url='https://x',command='x'}",
            "{command='x',args={false}}",
            "{command='x',typo=true}",
            "{url='https://x',oauth={unknown=true}}",
            "{url='https://x',headers={Authorization='literal'}}",
            "{command='x',env={TOKEN='literal'}}",
        ] {
            assert!(
                collect(
                    &format!("rb.opt.mcp = {{servers={{db={entry}}}}}"),
                    ConfigAuthority::User
                )
                .is_err()
            );
        }
        assert!(
            collect(
                "rb.opt.mcp = {servers={db={command='x'}}}",
                ConfigAuthority::Project
            )
            .is_err()
        );
    }

    #[test]
    fn mcp_lists_replace_and_null_clears() {
        let collected = collect(
            r#"
            rb.opt.mcp = {serve={tools={'read_file', 'grep'}}}
            rb.opt.mcp = {serve={tools={'glob'}}}
        "#,
            ConfigAuthority::User,
        )
        .unwrap();
        assert_eq!(
            collected.effective["mcp"]["serve"]["tools"],
            serde_json::json!(["glob"])
        );
        for (value, expected) in [
            ("rb.json.null", serde_json::Value::Null),
            ("rb.json.array({})", serde_json::json!([])),
        ] {
            let collected = collect(
                &format!("rb.opt.mcp = {{serve={{tools={value}}}}}"),
                ConfigAuthority::User,
            )
            .unwrap();
            assert_eq!(collected.effective["mcp"]["serve"]["tools"], expected);
        }
    }
}
