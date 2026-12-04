//! One entry per server name across files. The whole entry of the highest
//! layer wins: fields are never merged, so a project file cannot change half
//! of a user's server.

use super::ServerSpec;

/// The servers in force, given each layer's servers lowest first, and a note
/// for each entry a higher layer replaced. Sorted by name.
pub fn merge(layers: Vec<Vec<ServerSpec>>) -> (Vec<ServerSpec>, Vec<String>) {
    let mut chosen: std::collections::BTreeMap<String, ServerSpec> = Default::default();
    let mut notes = Vec::new();
    for layer in layers {
        for spec in layer {
            if let Some(previous) = chosen.get(&spec.name) {
                notes.push(format!(
                    "server \"{}\" from {} replaces the one from {}",
                    spec.name,
                    origin(&spec),
                    origin(previous)
                ));
            }
            chosen.insert(spec.name.clone(), spec);
        }
    }
    (chosen.into_values().collect(), notes)
}

fn origin(spec: &ServerSpec) -> String {
    spec.source
        .clone()
        .unwrap_or_else(|| spec.scope.as_str().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scope;

    fn spec(name: &str, command: &str, source: &str, scope: Scope) -> ServerSpec {
        let mut spec = ServerSpec::stdio(name, command, vec![]);
        spec.source = Some(source.into());
        spec.scope = scope;
        spec
    }

    #[test]
    fn the_highest_layer_wins_the_whole_entry_and_says_so() {
        let mut user = spec(
            "db",
            "user-db",
            "~/.config/rustbucket/mcp.json",
            Scope::User,
        );
        user.tool_timeout_ms = Some(9);
        let project = spec("db", "project-db", ".mcp.json", Scope::Project);
        let other = spec("fs", "fs", ".mcp.json", Scope::Project);
        let (servers, notes) = merge(vec![vec![user], vec![project, other]]);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "db");
        assert_eq!(servers[0].transport.target(), "project-db");
        assert_eq!(servers[0].tool_timeout_ms, None, "no field merge");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains(".mcp.json"));
        assert!(notes[0].contains("~/.config/rustbucket/mcp.json"));
    }
}
