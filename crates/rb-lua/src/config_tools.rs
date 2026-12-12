//! Registration of `rb.opt.tools`, shared by every config host.
use crate::config::ConfigCollector;
use rb_schema::config::ToolOptions;

/// Register `tools` with `max_result_chars` as the host's default. The
/// other fields start at the tools' own defaults.
pub fn register_tool_options(
    collector: &mut ConfigCollector,
    max_result_chars: usize,
) -> Result<(), String> {
    collector.register(
        "tools",
        ToolOptions::with_max_result_chars(max_result_chars),
        ToolOptions::check,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::{ConfigAuthority, ConfigOrigin};

    fn collect(body: &str) -> mlua::Result<crate::config::CollectedConfig> {
        let mut collector = ConfigCollector::default();
        register_tool_options(&mut collector, 30_000).unwrap();
        collector.collect(
            &mlua::Lua::new(),
            body,
            ConfigOrigin {
                authority: ConfigAuthority::User,
                layer: "user".into(),
                source: "test".into(),
            },
        )
    }

    #[test]
    fn defaults_are_the_tools_own_numbers() {
        let c = collect("rb.opt.tools = { max_result_chars = 1000 }").unwrap();
        let tools = &c.effective["tools"];
        assert_eq!(tools["max_result_chars"], 1000);
        assert_eq!(tools["disabled"], serde_json::json!([]));
        assert_eq!(tools["read_file"]["max_lines"], 2000);
        assert_eq!(tools["read_file"]["max_bytes"], 51_200);
        assert_eq!(tools["use_skill"]["max_loaded"], 16);
        assert_eq!(tools["ask"]["enabled"], true);
        assert_eq!(tools["web_search"]["enabled"], false);
    }

    #[test]
    fn values_in_range_apply_and_nested_objects_merge() {
        let c = collect(
            "rb.opt.tools = { disabled = { 'web_fetch', 'shell' }, read_file = { max_lines = 5000 } }; rb.opt.tools = { read_file = { max_bytes = 100000 }, use_skill = { max_loaded = 40 } }",
        )
        .unwrap();
        let tools = &c.effective["tools"];
        assert_eq!(tools["disabled"], serde_json::json!(["web_fetch", "shell"]));
        assert_eq!(tools["read_file"]["max_lines"], 5000);
        assert_eq!(tools["read_file"]["max_bytes"], 100_000);
        assert_eq!(tools["use_skill"]["max_loaded"], 40);
    }

    #[test]
    fn bad_values_are_rejected_with_the_field_named() {
        for (body, field) in [
            (
                "{ read_file = { max_lines = 49 } }",
                "tools.read_file.max_lines",
            ),
            (
                "{ read_file = { max_lines = 100001 } }",
                "tools.read_file.max_lines",
            ),
            (
                "{ read_file = { max_bytes = 100 } }",
                "tools.read_file.max_bytes",
            ),
            (
                "{ read_file = { max_bytes = 3000000 } }",
                "tools.read_file.max_bytes",
            ),
            (
                "{ use_skill = { max_loaded = 0 } }",
                "tools.use_skill.max_loaded",
            ),
            (
                "{ use_skill = { max_loaded = 257 } }",
                "tools.use_skill.max_loaded",
            ),
            ("{ disabled = { '' } }", "tools.disabled"),
            ("{ disabled = { 'a b' } }", "tools.disabled"),
            ("{ disabled = { 'a/b' } }", "tools.disabled"),
        ] {
            let err = collect(&format!("rb.opt.tools = {body}")).err().unwrap();
            assert!(err.to_string().contains(field), "{body}: {err}");
        }
        for body in [
            "{ disabled = 'web_fetch' }",
            "{ disabled = { 1 } }",
            "{ read_file = { max_lines = '2000' } }",
            "{ read_file = { max_lines = -1 } }",
            "{ read_file = { typo = 1 } }",
            "{ use_skill = false }",
            "{ web_search = { endpoint = 'https://example.com' } }",
            "{ typo = 1 }",
        ] {
            assert!(
                collect(&format!("rb.opt.tools = {body}")).is_err(),
                "{body}"
            );
        }
    }
}
