//! The path-scope side the host needs after a decision: the tool result when
//! the user declines to open a directory. The gate itself runs inside
//! `PermissionEngine`'s `ToolGate` check and lives with it in
//! `rb_tools::permissions::path_scope`.

use rb_tools::scope::ScopeNeed;

/// The tool result when the user declines to open a directory.
pub fn declined(needs: &[ScopeNeed], reason: Option<&str>) -> String {
    let dirs: Vec<String> = needs.iter().map(|n| n.dir.display().to_string()).collect();
    let mut text = format!(
        "Tool call denied by the user. It did not run. {} is outside the workspace. \
         The user can add the directory with /add-dir {}.",
        dirs.join(", "),
        dirs.join(" "),
    );
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        text.push_str(&format!(" Reason: {reason}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_tools::scope::PathAccess;
    use std::path::PathBuf;

    #[test]
    fn declined_tells_the_model_how_the_user_can_widen_the_scope() {
        let text = declined(
            &[ScopeNeed {
                dir: PathBuf::from("/srv/data"),
                access: PathAccess::Read,
                path: "/srv/data/a.csv".to_string(),
            }],
            Some("not that one"),
        );
        assert!(text.contains("outside the workspace"), "{text}");
        assert!(text.contains("/add-dir /srv/data"), "{text}");
        assert!(text.contains("Reason: not that one"), "{text}");
    }
}
