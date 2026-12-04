//! Session-host overrides. Keep only explicit patches, never collection
//! defaults, so a field no file set keeps the host's value.
use crate::config::McpConfig;
use rb_lua::config_mcp::RuntimeOptions;
use rb_schema::config_mcp::patched;

#[derive(Clone, Default)]
pub(super) struct Overrides(
    serde_json::Value,
    /// The `file:line` of the last assignment that named each server.
    std::collections::BTreeMap<String, String>,
);

impl Overrides {
    pub(super) fn patch(&mut self, patch: &serde_json::Value, source: &str) {
        self.0 = patched(&self.0, patch);
        if let Some(servers) = patch.get("servers").and_then(serde_json::Value::as_object) {
            for name in servers.keys() {
                self.1.insert(name.clone(), source.to_string());
            }
        }
    }

    pub(super) fn source_of(&self, server: &str) -> Option<String> {
        self.1.get(server).cloned()
    }

    pub(super) fn servers(&self) -> rb_schema::config_mcp::Servers {
        self.0
            .get("servers")
            .map(|v| serde_json::from_value(v.clone()).expect("validated servers"))
            .unwrap_or_default()
    }

    pub(super) fn resolve(&self, fallback: McpConfig) -> McpConfig {
        if self.0.is_null() {
            return fallback;
        }
        let defaults = RuntimeOptions {
            startup_timeout_ms: fallback.startup_timeout_ms,
            call_idle_timeout_ms: fallback.call_idle_timeout_ms,
            connect_wait_ms: fallback.connect_wait_ms,
            name_cap: fallback.name_cap,
            serve: rb_schema::config::McpServeOptions {
                tools: fallback.serve_tools,
            },
            servers: Default::default(),
        };
        // These patches passed the shared strict validator before publication.
        let value: RuntimeOptions = serde_json::from_value(patched(
            &serde_json::to_value(defaults).expect("MCP options serialize"),
            &self.0,
        ))
        .expect("validated MCP runtime options");
        McpConfig {
            startup_timeout_ms: value.startup_timeout_ms,
            call_idle_timeout_ms: value.call_idle_timeout_ms,
            connect_wait_ms: value.connect_wait_ms,
            name_cap: value.name_cap,
            serve_tools: value.serve.tools,
        }
    }
}
