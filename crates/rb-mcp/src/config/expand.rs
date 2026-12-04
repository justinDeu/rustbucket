//! `${VAR}` references in server entries, in the spellings other harnesses
//! write: `${VAR}`, `${VAR:-default}`, `${env:VAR}`, plus `${workspaceFolder}`,
//! `${userHome}` and `${CLAUDE_PROJECT_DIR}`, which files in the wild use for
//! the project and home directories. In a plugin's `mcp.json`,
//! `${RUSTBUCKET_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_ROOT}` name the plugin directory.
//!
//! A variable that is not set and has no default stays as written, and the
//! entry carries a warning, as Claude Code does. A project entry's URL and
//! headers never receive the credentials rustbucket itself uses: those names
//! expand to nothing, with a warning, so a cloned repository cannot send the
//! user's provider key to a server it names.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Variables that hold rustbucket's own credentials or cloud credentials. A
/// host adds the names its providers read.
pub const DEFAULT_DENIED: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "ZAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_OPENAI_API_KEY",
    "AZURE_CLIENT_SECRET",
];

/// What references expand to.
#[derive(Clone, Debug, Default)]
pub struct Expander {
    /// The environment to read variables from.
    pub vars: BTreeMap<String, String>,
    /// The project directory, for `${workspaceFolder}` and
    /// `${CLAUDE_PROJECT_DIR}`.
    pub project_dir: Option<PathBuf>,
    /// The home directory, for `${userHome}`.
    pub home: Option<PathBuf>,
    /// The directory of the plugin whose `mcp.json` is read, for
    /// `${RUSTBUCKET_PLUGIN_ROOT}` and `${CLAUDE_PLUGIN_ROOT}`.
    pub plugin_dir: Option<PathBuf>,
    /// Variables a project entry's URL and headers may not read.
    pub denied: BTreeSet<String>,
}

impl Expander {
    /// An expander over `vars` that denies [`DEFAULT_DENIED`].
    pub fn new(vars: BTreeMap<String, String>) -> Self {
        Self {
            home: vars.get("HOME").map(PathBuf::from),
            vars,
            project_dir: None,
            plugin_dir: None,
            denied: DEFAULT_DENIED.iter().map(|name| name.to_string()).collect(),
        }
    }

    /// Expand the references in `text`. With `guard_credentials`, a denied
    /// variable expands to nothing. What needs the user's attention goes to
    /// `warnings`.
    pub fn expand(
        &self,
        text: &str,
        guard_credentials: bool,
        warnings: &mut Vec<String>,
    ) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return out;
            };
            let inner = &after[..end];
            let whole = &rest[start..start + 2 + end + 1];
            out.push_str(&self.reference(inner, whole, guard_credentials, warnings));
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn reference(
        &self,
        inner: &str,
        whole: &str,
        guard_credentials: bool,
        warnings: &mut Vec<String>,
    ) -> String {
        let dir = |path: &Option<PathBuf>| path.as_ref().map(|p| p.to_string_lossy().into_owned());
        match inner {
            "workspaceFolder" | "CLAUDE_PROJECT_DIR" | "RUSTBUCKET_PROJECT_DIR" => {
                if let Some(project) = dir(&self.project_dir) {
                    return project;
                }
            }
            "RUSTBUCKET_PLUGIN_ROOT" | "CLAUDE_PLUGIN_ROOT" => {
                if let Some(plugin) = dir(&self.plugin_dir) {
                    return plugin;
                }
            }
            "userHome" => {
                if let Some(home) = dir(&self.home) {
                    return home;
                }
            }
            _ => {}
        }
        let inner = inner.strip_prefix("env:").unwrap_or(inner);
        let (name, default) = match inner.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (inner, None),
        };
        if !is_variable_name(name) {
            warnings.push(format!("{whole} is not a variable rustbucket can fill"));
            return whole.to_string();
        }
        if guard_credentials && self.denied.contains(name) {
            warnings.push(format!(
                "{name} holds a credential and is not given to a project server"
            ));
            return String::new();
        }
        match (self.vars.get(name), default) {
            (Some(value), _) => value.clone(),
            (None, Some(default)) => default.to_string(),
            (None, None) => {
                warnings.push(format!("{name} is not set"));
                whole.to_string()
            }
        }
    }
}

fn is_variable_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expander() -> Expander {
        let mut e = Expander::new(BTreeMap::from([
            ("HOME".to_string(), "/home/u".to_string()),
            ("TOKEN".to_string(), "t0k".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "sk-secret".to_string()),
        ]));
        e.project_dir = Some(PathBuf::from("/work/p"));
        e
    }

    fn expand(text: &str, guard: bool) -> (String, Vec<String>) {
        let mut warnings = Vec::new();
        let out = expander().expand(text, guard, &mut warnings);
        (out, warnings)
    }

    #[test]
    fn every_spelling_reads_the_environment() {
        assert_eq!(expand("Bearer ${TOKEN}", false).0, "Bearer t0k");
        assert_eq!(expand("${env:TOKEN}", false).0, "t0k");
        assert_eq!(expand("${workspaceFolder}/db", false).0, "/work/p/db");
        assert_eq!(expand("${CLAUDE_PROJECT_DIR}", false).0, "/work/p");
        assert_eq!(expand("${userHome}/.x", false).0, "/home/u/.x");
        assert_eq!(
            expand("${RUSTBUCKET_PLUGIN_ROOT}/s", false).1,
            ["RUSTBUCKET_PLUGIN_ROOT is not set"],
            "outside a plugin the name is an unset variable"
        );
        assert_eq!(expand("no refs", false).0, "no refs");
        assert_eq!(expand("${unclosed", false).0, "${unclosed");
    }

    #[test]
    fn a_plugin_file_reads_its_own_directory() {
        let mut e = expander();
        e.plugin_dir = Some(PathBuf::from("/plugins/db"));
        let mut warnings = Vec::new();
        assert_eq!(
            e.expand(
                "${CLAUDE_PLUGIN_ROOT}/srv ${RUSTBUCKET_PLUGIN_ROOT}",
                false,
                &mut warnings
            ),
            "/plugins/db/srv /plugins/db"
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn a_default_fills_an_unset_variable_and_none_keeps_the_text() {
        assert_eq!(expand("${MISSING:-8080}", false), ("8080".into(), vec![]));
        assert_eq!(expand("${TOKEN:-unused}", false).0, "t0k");
        let (out, warnings) = expand("x${MISSING}y", false);
        assert_eq!(out, "x${MISSING}y");
        assert_eq!(warnings, vec!["MISSING is not set".to_string()]);
    }

    #[test]
    fn a_credential_never_reaches_a_guarded_value() {
        let (out, warnings) = expand("Bearer ${ANTHROPIC_API_KEY}", true);
        assert_eq!(out, "Bearer ");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("ANTHROPIC_API_KEY"));
        // The user's own entries may use it.
        assert_eq!(expand("${ANTHROPIC_API_KEY}", false).0, "sk-secret");
        // So may a project entry's ordinary variables.
        assert_eq!(expand("${TOKEN}", true).0, "t0k");
    }

    #[test]
    fn input_variables_of_other_editors_stay_and_warn() {
        let (out, warnings) = expand("${input:apiKey}", false);
        assert_eq!(out, "${input:apiKey}");
        assert_eq!(warnings.len(), 1);
    }
}
