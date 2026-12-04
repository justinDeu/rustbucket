//! The names the model sees: `mcp__<server>__<tool>`, as Claude Code and
//! Codex write them, so permission rules and hook matchers carry over.
//!
//! MCP allows `.` in tool names and providers do not, so every character
//! outside `A-Z a-z 0-9 _ -` becomes `_`. A name longer than the cap, or one
//! that collides with a name already given after that, is cut and ends in `_`
//! and 12 hex digits of a SHA-256 over the server and the raw tool name. The
//! call is routed by the stored server and raw name, never by parsing this.

use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// The default cap. Anthropic allows 128. Tool names stay in the transcript,
/// so they must stay valid for every provider a session may switch to, and
/// 64 is the conservative figure.
pub const DEFAULT_NAME_CAP: usize = 64;

/// Gives out unique qualified names for one session.
#[derive(Debug, Default)]
pub struct Namer {
    cap: usize,
    given: BTreeSet<String>,
}

impl Namer {
    pub fn new(cap: usize) -> Self {
        Self {
            // Room for the prefix, one character and the suffix.
            cap: cap.max(32),
            given: BTreeSet::new(),
        }
    }

    /// The qualified name of `tool` on `server`. `server` is a valid server
    /// name (see [`crate::config::valid_server_name`]).
    pub fn qualify(&mut self, server: &str, tool: &str) -> String {
        let plain = format!("mcp__{server}__{}", sanitize(tool));
        let name = if plain.len() <= self.cap && !self.given.contains(&plain) {
            plain
        } else {
            let suffix = hash_suffix(server, tool);
            let keep = self.cap - suffix.len() - 1;
            // `plain` is ASCII after sanitizing, so any cut is a char boundary.
            format!("{}_{suffix}", &plain[..keep.min(plain.len())])
        };
        self.given.insert(name.clone());
        name
    }
}

fn sanitize(tool: &str) -> String {
    let out: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() { "_".to_string() } else { out }
}

fn hash_suffix(server: &str, tool: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.as_bytes());
    hasher.update([0]);
    hasher.update(tool.as_bytes());
    hasher
        .finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(name: &str, cap: usize) -> bool {
        (1..=cap).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[test]
    fn a_name_is_prefixed_and_anything_odd_in_it_becomes_an_underscore() {
        let mut namer = Namer::new(64);
        for (server, tool, expected) in [
            ("github", "create_issue", "mcp__github__create_issue"),
            ("fs", "files.read v2", "mcp__fs__files_read_v2"),
            ("fs", "", "mcp__fs___"),
        ] {
            assert_eq!(namer.qualify(server, tool), expected, "{server} {tool:?}");
        }
    }

    #[test]
    fn a_collision_after_sanitizing_gets_a_hash_suffix() {
        let mut namer = Namer::new(64);
        let first = namer.qualify("fs", "a.b");
        let second = namer.qualify("fs", "a_b");
        assert_eq!(first, "mcp__fs__a_b");
        assert_ne!(first, second);
        assert!(second.starts_with("mcp__fs__a_b_"), "{second}");
        assert!(valid(&second, 64));
    }

    #[test]
    fn a_long_name_is_cut_to_the_cap_and_stays_unique() {
        let mut namer = Namer::new(64);
        let long_a = format!("{}a", "x".repeat(100));
        let long_b = format!("{}b", "x".repeat(100));
        let a = namer.qualify("server", &long_a);
        let b = namer.qualify("server", &long_b);
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(valid(&a, 64) && valid(&b, 64));
    }

    // Every name is valid for providers, within the cap, and unique, for a
    // spread of awkward inputs.
    #[test]
    fn names_are_valid_capped_and_unique_for_many_inputs() {
        let tools: Vec<String> = (0..300)
            .map(|i| {
                let base = ["a.b", "a_b", "a-b", "ünïcode", "x y", "", "slash/name"][i % 7];
                format!("{base}{}", "z".repeat(i % 90))
            })
            .collect();
        for cap in [32, 64, 128] {
            let mut namer = Namer::new(cap);
            let mut seen = BTreeSet::new();
            for (i, tool) in tools.iter().enumerate() {
                let server = ["s", "server-long_name", "x"][i % 3];
                let name = namer.qualify(server, &format!("{tool}{i}"));
                assert!(valid(&name, cap), "{name} at cap {cap}");
                assert!(seen.insert(name.clone()), "duplicate {name}");
            }
        }
    }
}
