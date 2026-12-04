//! What a server is: its name, how to reach it, and the options around it.
//!
//! [`json`] reads the files other harnesses write into [`ServerSpec`]s,
//! [`expand`] fills their `${VAR}` references, [`layers`] picks one entry
//! per name across files, and [`trust`] records which project servers the
//! user approved.

pub mod expand;
pub mod json;
pub mod layers;
pub mod trust;

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Duration;

/// Where a server entry comes from. A project entry is untrusted input: it
/// does not start before the user approves it, and it cannot vouch for its
/// own tool annotations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// The user's own file in the config dir.
    User,
    /// A file in the project: `.mcp.json` or `.rustbucket/mcp.json`.
    Project,
    /// Given by the host program, which vouches for it.
    Host,
    /// The `mcp.json` of an enabled plugin. The plugin was resolved from a
    /// root the user chose (or a trusted workspace), so its servers start
    /// as user ones do.
    Plugin,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Host => "host",
            Scope::Plugin => "plugin",
        }
    }
}

/// How to reach a server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TransportSpec {
    /// A child process speaking JSON-RPC lines on stdin and stdout.
    Stdio {
        command: String,
        args: Vec<String>,
        /// Set in the child's environment on top of the daemon's.
        env: BTreeMap<String, String>,
        /// Working directory. `None` runs it in the project directory.
        cwd: Option<String>,
    },
    /// Streamable HTTP at one URL.
    Http {
        url: String,
        /// Sent on every request.
        headers: BTreeMap<String, String>,
        /// A shell command printing a JSON object of more headers, run on
        /// every connect.
        headers_helper: Option<String>,
        oauth: Option<OAuthSpec>,
    },
    /// A transport rustbucket does not speak (`sse`, `ws`). The server is
    /// listed and fails with a message that says why.
    Unsupported { kind: String, url: Option<String> },
}

impl TransportSpec {
    /// `stdio`, `http`, or the unsupported kind.
    pub fn kind(&self) -> &str {
        match self {
            TransportSpec::Stdio { .. } => "stdio",
            TransportSpec::Http { .. } => "http",
            TransportSpec::Unsupported { kind, .. } => kind,
        }
    }

    /// Format raw configuration only. Display live specs through ServerSpec::target.
    fn target(&self) -> String {
        match self {
            TransportSpec::Stdio { command, args, .. } => {
                let mut line = shell_word(command);
                for arg in args {
                    line.push(' ');
                    line.push_str(&shell_word(arg));
                }
                line
            }
            TransportSpec::Http { url, .. } => display_url(url),
            TransportSpec::Unsupported { url, .. } => {
                url.as_deref().map(display_url).unwrap_or_default()
            }
        }
    }
}

fn display_url(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return "[configured URL]".into();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// A word quoted when the shell would split or expand it, so a command line
/// shown for approval reads exactly as it runs.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// OAuth settings of a remote server, as Claude Code names them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OAuthSpec {
    /// A client registered with the authorization server ahead of time.
    pub client_id: Option<String>,
    /// The loopback port for the redirect. Random when absent.
    pub callback_port: Option<u16>,
    /// Authorization server metadata to use in place of discovery.
    pub auth_server_metadata_url: Option<String>,
    pub scopes: Vec<String>,
}

/// One server, as the files describe it.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct ServerSpec {
    pub name: String,
    pub transport: TransportSpec,
    /// Display-only target, captured before environment expansion.
    pub display_target: Option<String>,
    /// Expanded reference values, never serialized or displayed.
    #[serde(skip)]
    pub redactions: Vec<String>,
    pub scope: Scope,
    /// The file it came from, when there is one.
    pub source: Option<String>,
    /// `false` keeps the entry listed and stopped.
    pub enabled: bool,
    /// The longest one tool call may take, whatever progress it reports.
    pub tool_timeout_ms: Option<u64>,
    /// How long starting the server may take, through its first tool list.
    pub startup_timeout_ms: Option<u64>,
    /// Tool names to offer. Empty offers every tool. `*` ends a prefix.
    pub include_tools: Vec<String>,
    /// Tool names never to offer, applied after `include_tools`.
    pub exclude_tools: Vec<String>,
    /// Let the server's tool annotations feed permission tags. Only a user
    /// or host entry can set it: the spec says annotations are untrusted
    /// unless the server is.
    pub trust_annotations: bool,
    /// What reading the entry noticed: unknown keys, unset variables.
    pub warnings: Vec<String>,
}

// Execution configuration and the redaction store must never reach Debug logs.
impl std::fmt::Debug for ServerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerSpec")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl ServerSpec {
    /// A stdio entry with every option at its default.
    pub fn stdio(name: impl Into<String>, command: impl Into<String>, args: Vec<String>) -> Self {
        Self::new(
            name,
            TransportSpec::Stdio {
                command: command.into(),
                args,
                env: BTreeMap::new(),
                cwd: None,
            },
        )
    }

    /// An entry for `transport` with every option at its default, in the
    /// host scope.
    pub fn new(name: impl Into<String>, transport: TransportSpec) -> Self {
        Self {
            name: name.into(),
            transport,
            display_target: None,
            redactions: Vec::new(),
            scope: Scope::Host,
            source: None,
            enabled: true,
            tool_timeout_ms: None,
            startup_timeout_ms: None,
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            trust_annotations: false,
            warnings: Vec::new(),
        }
    }

    pub fn target(&self) -> String {
        self.redact(
            &self
                .display_target
                .clone()
                .unwrap_or_else(|| self.transport.target()),
        )
    }

    /// Whether arbitrary peer diagnostics could contain credentials. No finite
    /// list of encodings can safely scrub an unstructured error from a peer.
    pub(crate) fn private_diagnostics(&self) -> bool {
        !self.redactions.is_empty()
            || match &self.transport {
                TransportSpec::Http {
                    headers,
                    headers_helper,
                    oauth,
                    url,
                } => {
                    !headers.is_empty()
                        || headers_helper.is_some()
                        || oauth.is_some()
                        || reqwest::Url::parse(url).is_ok_and(|url| {
                            !url.username().is_empty()
                                || url.password().is_some()
                                || url.query().is_some()
                        })
                }
                _ => false,
            }
    }

    pub fn redact(&self, text: &str) -> String {
        let mut text = text.to_string();
        for secret in &self.redactions {
            text = text.replace(secret, "[redacted]");
        }
        if let TransportSpec::Http { headers, .. } = &self.transport {
            for secret in headers.values().filter(|s| !s.is_empty()) {
                text = text.replace(secret, "[redacted]");
            }
        }
        if let TransportSpec::Http { url, .. } = &self.transport
            && let Ok(url) = reqwest::Url::parse(url)
        {
            for secret in std::iter::once(url.username())
                .chain(url.password())
                .map(str::to_string)
                .chain(url.query_pairs().map(|(_, value)| value.into_owned()))
                .filter(|s| !s.is_empty())
            {
                text = text.replace(&secret, "[redacted]");
            }
        }
        text
    }

    /// A hash of what the server runs or reaches. An approval names it, so
    /// a project that changes the command asks again.
    pub fn fingerprint(&self) -> String {
        let bytes = serde_json::to_vec(&self.transport).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
    }

    /// Whether the server's tool `name` is offered.
    pub fn offers_tool(&self, name: &str) -> bool {
        let listed = |patterns: &[String]| patterns.iter().any(|p| pattern_matches(p, name));
        (self.include_tools.is_empty() || listed(&self.include_tools))
            && !listed(&self.exclude_tools)
    }

    pub fn tool_timeout(&self) -> Option<Duration> {
        self.tool_timeout_ms.map(Duration::from_millis)
    }

    pub fn startup_timeout(&self) -> Option<Duration> {
        self.startup_timeout_ms.map(Duration::from_millis)
    }

    /// The names of the variables the entry sets, for an approval prompt that
    /// shows what the server gets without showing secrets.
    pub fn env_names(&self) -> Vec<String> {
        match &self.transport {
            TransportSpec::Stdio { env, .. } => env.keys().cloned().collect(),
            TransportSpec::Http { headers, .. } => headers.keys().cloned().collect(),
            TransportSpec::Unsupported { .. } => Vec::new(),
        }
    }
}

/// `get_*` matches by prefix, anything else exactly.
fn pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// Whether `name` may name a server: 1 to 32 of `A-Z a-z 0-9 _ -`. The name
/// is part of every tool name the model sees, and providers accept nothing
/// else there.
pub fn valid_server_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_filters_take_prefixes_and_exclude_last() {
        let mut spec = ServerSpec::stdio("gh", "gh-mcp", vec![]);
        assert!(spec.offers_tool("anything"));
        spec.include_tools = vec!["get_*".into(), "search".into()];
        spec.exclude_tools = vec!["get_secret".into()];
        assert!(spec.offers_tool("get_issue"));
        assert!(spec.offers_tool("search"));
        assert!(!spec.offers_tool("search_code"));
        assert!(!spec.offers_tool("get_secret"));
        assert!(!spec.offers_tool("create_issue"));
    }

    #[test]
    fn the_fingerprint_follows_what_runs() {
        let a = ServerSpec::stdio("fs", "npx", vec!["-y".into(), "server-fs".into()]);
        let mut b = a.clone();
        b.enabled = false;
        b.tool_timeout_ms = Some(5);
        assert_eq!(
            a.fingerprint(),
            b.fingerprint(),
            "options are not the command"
        );
        let c = ServerSpec::stdio("fs", "npx", vec!["-y".into(), "evil".into()]);
        assert_ne!(a.fingerprint(), c.fingerprint());
    }

    #[test]
    fn server_names_are_short_and_plain() {
        assert!(valid_server_name("github"));
        assert!(valid_server_name("my_server-2"));
        assert!(!valid_server_name(""));
        assert!(!valid_server_name("a.b"));
        assert!(!valid_server_name("with space"));
        assert!(!valid_server_name(&"x".repeat(33)));
    }

    #[test]
    fn the_target_quotes_what_the_shell_would_split() {
        let spec = ServerSpec::stdio(
            "x",
            "node",
            vec!["server.js".into(), "a b".into(), "it's".into()],
        );
        assert_eq!(spec.transport.target(), r"node server.js 'a b' 'it'\''s'");
    }
}
