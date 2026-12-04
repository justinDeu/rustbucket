//! The same two servers, written the way each harness writes them, load to
//! the same entries.

use rb_mcp::config::expand::Expander;
use rb_mcp::config::{Scope, ServerSpec, TransportSpec, json};
use std::collections::BTreeMap;
use std::path::Path;

const FIXTURES: &[&str] = &[
    "claude-code.mcp.json",
    "claude-desktop.json",
    "cursor.mcp.json",
    "vscode.mcp.json",
    "gemini.settings.json",
];

fn load(name: &str) -> (Vec<ServerSpec>, Vec<String>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path).unwrap();
    let mut expander = Expander::new(BTreeMap::from([
        ("API_TOKEN".to_string(), "t0k".to_string()),
        ("HOME".to_string(), "/home/u".to_string()),
    ]));
    expander.project_dir = Some("/work".into());
    let parsed = json::parse(&text, Scope::User, name, &expander);
    let warnings = parsed
        .servers
        .iter()
        .flat_map(|s| s.warnings.clone())
        .collect();
    let servers = parsed
        .servers
        .into_iter()
        .map(|mut spec| {
            spec.source = None;
            // Files use different references for the same connection facts.
            spec.display_target = None;
            spec.redactions.clear();
            spec.warnings.clear();
            spec
        })
        .collect();
    assert!(parsed.problems.is_empty(), "{name}: {:?}", parsed.problems);
    (servers, warnings)
}

#[test]
fn every_harness_shape_loads_to_the_same_entries() {
    let (expected, _) = load(FIXTURES[0]);
    assert_eq!(expected.len(), 2);
    assert_eq!(
        expected[0].transport,
        TransportSpec::Stdio {
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-filesystem".into(),
                "/work".into(),
            ],
            env: BTreeMap::from([("LOG_LEVEL".into(), "warn".into())]),
            cwd: None,
        }
    );
    assert_eq!(
        expected[1].transport,
        TransportSpec::Http {
            url: "https://mcp.example.com/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer t0k".into())]),
            headers_helper: None,
            oauth: None,
        }
    );
    for name in &FIXTURES[1..] {
        let (servers, _) = load(name);
        assert_eq!(servers, expected, "{name}");
    }
}

#[test]
fn foreign_keys_are_named_and_never_fatal() {
    let (_, warnings) = load("gemini.settings.json");
    assert_eq!(warnings, vec!["ignored keys: trust".to_string()]);
    let (_, warnings) = load("claude-code.mcp.json");
    assert!(warnings.is_empty(), "{warnings:?}");
}
