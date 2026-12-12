use serde::{Deserialize, Serialize};

/// Identity of a tool being permission-checked. Known builtins are explicit
/// variants so the engine can branch on them (today: only Shell, which carries
/// a command parameter to parse). Unknown / future (e.g. Lua-defined) tools
/// parse to `Other(name)` so they still flow through rule matching without
/// erroring — a closed enum would break the moment custom tools land.
///
/// The serialized form is a plain string (the canonical name), so persisted
/// `RuleMatcher` JSON (`{"tool": "shell", ...}`) and any future IPC stay
/// stable and forward-compatible with tools that do not have a variant yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolName {
    Shell,
    ReadFile,
    WriteFile,
    EditFile,
    UseSkill,
    Grep,
    Glob,
    WebFetch,
    WebSearch,
    Other(String),
}

impl ToolName {
    /// Parse from the tool descriptor name / Lua rule string. Known names map
    /// to their variant; anything else becomes `Other`. This is the single
    /// boundary that decides a tool's identity — call it where names enter the
    /// permission system.
    ///
    /// Inherent (not `std::str::FromStr`) because the parse is infallible —
    /// every string is a valid `ToolName` (unknowns become `Other`), so an
    /// `Err` associated type would be meaningless.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(name: &str) -> Self {
        match name {
            "shell" => ToolName::Shell,
            "read_file" => ToolName::ReadFile,
            "write_file" => ToolName::WriteFile,
            "edit_file" => ToolName::EditFile,
            "use_skill" => ToolName::UseSkill,
            "grep" => ToolName::Grep,
            "glob" => ToolName::Glob,
            "web_fetch" => ToolName::WebFetch,
            "web_search" => ToolName::WebSearch,
            other => ToolName::Other(other.to_string()),
        }
    }

    /// The canonical string used in tags, Lua rules, and diagnostics.
    pub fn as_str(&self) -> &str {
        match self {
            ToolName::Shell => "shell",
            ToolName::ReadFile => "read_file",
            ToolName::WriteFile => "write_file",
            ToolName::EditFile => "edit_file",
            ToolName::UseSkill => "use_skill",
            ToolName::Grep => "grep",
            ToolName::Glob => "glob",
            ToolName::WebFetch => "web_fetch",
            ToolName::WebSearch => "web_search",
            ToolName::Other(s) => s,
        }
    }
}

impl std::fmt::Display for ToolName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Serialize as the canonical plain string so persisted rule JSON and any IPC
/// wire form stay `{"tool": "shell"}` (not an internally-tagged enum object).
impl Serialize for ToolName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Deserialize from the canonical plain string. Anything unknown lands in
/// `Other`, mirroring `from_str` and keeping old persisted rules readable as
/// new tools are introduced.
impl<'de> Deserialize<'de> for ToolName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(ToolName::from_str(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_names_parse_to_their_variant() {
        assert_eq!(ToolName::from_str("shell"), ToolName::Shell);
        assert_eq!(ToolName::from_str("read_file"), ToolName::ReadFile);
        assert_eq!(ToolName::from_str("write_file"), ToolName::WriteFile);
        assert_eq!(ToolName::from_str("edit_file"), ToolName::EditFile);
        assert_eq!(ToolName::from_str("use_skill"), ToolName::UseSkill);
        assert_eq!(ToolName::from_str("grep"), ToolName::Grep);
        assert_eq!(ToolName::from_str("glob"), ToolName::Glob);
        assert_eq!(ToolName::from_str("web_fetch"), ToolName::WebFetch);
        // Any other name keeps its string.
        assert_eq!(
            ToolName::from_str("custom"),
            ToolName::Other("custom".into())
        );
    }

    #[test]
    fn as_str_round_trips_known_names() {
        assert_eq!(ToolName::Shell.as_str(), "shell");
        assert_eq!(ToolName::UseSkill.as_str(), "use_skill");
        assert_eq!(ToolName::Grep.as_str(), "grep");
        assert_eq!(ToolName::Glob.as_str(), "glob");
        assert_eq!(ToolName::WebFetch.as_str(), "web_fetch");
        assert_eq!(ToolName::Other("lua_tool".into()).as_str(), "lua_tool");
    }

    #[test]
    fn serializes_as_plain_string() {
        let json = serde_json::to_string(&ToolName::Shell).expect("serialize");
        assert_eq!(json, "\"shell\"");
        let other_json =
            serde_json::to_string(&ToolName::Other("lua_tool".into())).expect("serialize");
        assert_eq!(other_json, "\"lua_tool\"");
    }

    #[test]
    fn deserializes_known_and_unknown_strings() {
        let known: ToolName = serde_json::from_str("\"read_file\"").expect("deserialize known");
        assert_eq!(known, ToolName::ReadFile);
        let unknown: ToolName =
            serde_json::from_str("\"future_tool\"").expect("deserialize unknown");
        assert_eq!(unknown, ToolName::Other("future_tool".into()));
    }
}
