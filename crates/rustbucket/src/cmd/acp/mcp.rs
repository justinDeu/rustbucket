//! A peer can select a stdio server explicitly entrusted to this adapter.
//! The daemon receives only local plugin directories, never a peer's
//! command. It owns loading, policy, supervision and teardown as usual.

use anyhow::{Context, Result, bail, ensure};
use rb_ipc::{McpServerState, ServerEvent};
use rb_mcp::config::{Scope, ServerSpec, TransportSpec, expand::Expander, json};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Plugins(HashMap<String, Plugin>);

pub(super) struct Plugin {
    dir: String,
    spec: ServerSpec,
}

impl Plugins {
    pub fn load(dirs: Vec<PathBuf>) -> Result<Self> {
        let mut plugins = Self::default();
        for dir in dirs {
            ensure!(dir.is_absolute(), "--mcp-plugin requires an absolute path");
            let root = dir.canonicalize().context("Cannot resolve MCP plugin")?;
            let source = root.join("mcp.json");
            let meta = source
                .symlink_metadata()
                .context("Cannot inspect plugin mcp.json")?;
            ensure!(
                meta.is_file() && meta.len() <= super::MAX_LINE as u64,
                "Expected a regular plugin mcp.json of at most 8 MiB"
            );
            let text = std::fs::read_to_string(&source).context("Cannot read plugin mcp.json")?;
            // Decode JSON escapes too. Even a reference with an empty
            // fallback may expand to a different value in the daemon.
            let content: Value = serde_json::from_str(&text).context("Invalid plugin mcp.json")?;
            ensure!(
                !content.to_string().contains("${"),
                "MCP plugin must use literal values"
            );
            let parsed = json::parse(
                &text,
                Scope::Plugin,
                source.to_str().context("MCP plugin path must be UTF-8")?,
                &Expander::default(),
            );
            ensure!(
                parsed.problems.is_empty() && parsed.servers.len() == 1,
                "Each --mcp-plugin must declare exactly one stdio server"
            );
            let spec = parsed
                .servers
                .into_iter()
                .next()
                .context("Missing stdio MCP server")?;
            let fixed_program = matches!(&spec.transport,
                TransportSpec::Stdio { command, cwd: None, .. } if Path::new(command).is_absolute());
            ensure!(
                spec.enabled
                    && spec.warnings.is_empty()
                    && spec.redactions.is_empty()
                    && fixed_program,
                "MCP plugin requires an enabled stdio server with an absolute command, literal arguments and no cwd override"
            );
            let dir = root.to_string_lossy().into_owned();
            ensure!(
                plugins
                    .0
                    .insert(spec.name.clone(), Plugin { dir, spec })
                    .is_none(),
                "Duplicate MCP plugin server"
            );
        }
        Ok(plugins)
    }

    pub fn select(&self, servers: &Value) -> Result<Vec<&Plugin>> {
        if servers.is_null() {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let mut selected = Vec::new();
        for value in servers.as_array().context("Expected an mcpServers array")? {
            let server = Server::deserialize(value)
                .map_err(|_| anyhow::anyhow!("Expected a stdio MCP server"))?;
            ensure!(seen.insert(server.name), "Duplicate MCP server");
            let Some(plugin) = self.0.get(server.name) else {
                bail!("MCP server has no matching --mcp-plugin");
            };
            ensure!(
                server.matches(&plugin.spec.transport),
                "MCP server does not match its trusted plugin"
            );
            selected.push(plugin);
        }
        Ok(selected)
    }
}

#[derive(Deserialize)]
struct Server<'a> {
    #[serde(rename = "type", default)]
    kind: Option<&'a str>,
    name: &'a str,
    command: &'a str,
    args: Vec<String>,
    env: Vec<Variable>,
}

#[derive(Deserialize)]
struct Variable {
    name: String,
    value: String,
}

impl Server<'_> {
    fn matches(self, spec: &TransportSpec) -> bool {
        let TransportSpec::Stdio {
            command, args, env, ..
        } = spec
        else {
            return false;
        };
        let count = self.env.len();
        let variables: BTreeMap<_, _> = self.env.into_iter().map(|v| (v.name, v.value)).collect();
        self.kind.is_none_or(|k| k == "stdio")
            && self.command == command
            && self.args == *args
            && count == env.len()
            && variables == *env
    }
}

impl Plugin {
    pub fn dir(&self) -> String {
        self.dir.clone()
    }

    // Higher-priority user and project configuration can shadow plugin
    // servers. Do not claim the requested server was loaded in that case.
    pub fn check(&self, opened: &[ServerEvent]) -> Result<()> {
        let loaded = opened.iter().any(|event| {
            let ServerEvent::McpServers { servers, .. } = event else {
                return false;
            };
            servers.iter().any(|s| {
                s.name == self.spec.name
                    && s.source == self.spec.source
                    && s.scope == "plugin"
                    && s.transport == "stdio"
                    && matches!(
                        s.state,
                        McpServerState::Pending
                            | McpServerState::Connecting
                            | McpServerState::Ready
                    )
            })
        });
        ensure!(
            loaded,
            "MCP server unavailable or shadowed by another configuration"
        );
        Ok(())
    }
}
