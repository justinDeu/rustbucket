//! `tools/*.json` of a plugin (`lua-api.md` 6.3): a tool as data, read by
//! Rust. A host with no Lua gets these tools, and a plugin with no session
//! half can still ship them.
//!
//! One file is one tool, in the shape `rb.tools.register` takes with a
//! static `command` and no `run`:
//!
//! ```json
//! {
//!   "name": "cargo_metadata",
//!   "description": "Return Cargo workspace metadata as JSON.",
//!   "input_schema": { "type": "object", "properties": {}, "additionalProperties": false },
//!   "command": { "program": "cargo", "args": ["metadata", "--format-version", "1", "--no-deps"] },
//!   "permission": { "category": "read" },
//!   "timeout_ms": 30000
//! }
//! ```

use crate::script::tool_spec::{LuaFns, ToolSpec};

/// The tool a file declares, or what is wrong with it.
pub fn read(text: &str) -> Result<ToolSpec, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not valid JSON: {e}"))?;
    ToolSpec::parse(&value, LuaFns::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::tool_spec::{Action, Args};

    #[test]
    fn the_example_of_lua_api_6_3_reads() {
        let spec = read(
            r#"{
              "name": "cargo_metadata",
              "description": "Return Cargo workspace metadata as JSON.",
              "input_schema": { "type": "object", "properties": {}, "additionalProperties": false },
              "command": { "program": "cargo", "args": ["metadata", "--format-version", "1", "--no-deps"] },
              "permission": { "category": "read" },
              "timeout_ms": 30000
            }"#,
        )
        .unwrap();
        assert_eq!(spec.name, "cargo_metadata");
        let Action::Command(command) = spec.action else {
            panic!("a command");
        };
        assert_eq!(command.program, "cargo");
        assert_eq!(
            command.args,
            Args::Static(
                ["metadata", "--format-version", "1", "--no-deps"]
                    .map(String::from)
                    .to_vec()
            )
        );
    }

    #[test]
    fn a_file_that_is_not_json_or_has_no_command_is_an_error() {
        assert!(read("{").unwrap_err().starts_with("not valid JSON"));
        let error =
            read(r#"{"name": "x", "description": "d", "input_schema": {"type": "object"}}"#)
                .unwrap_err();
        assert!(error.contains("needs run or command"), "{error}");
        let error = read("[1]").unwrap_err();
        assert!(error.contains("must be a table"), "{error}");
    }
}
