//! Bounded, display-safe focus for child runs. Never expose a whole task.

pub fn agent_focus(title: Option<&str>, task: &str) -> String {
    fn clean(text: &str, fallback: bool) -> Option<String> {
        let first = text.lines().next().unwrap_or("");
        let mut words = Vec::new();
        for word in first.split_whitespace().take(if fallback { 8 } else { 16 }) {
            // Neither model-supplied titles nor tasks are trusted display text.
            // Stop before tokens that look like credentials, paths or URLs.
            if (word.contains(['=', '/', '\\', '@', ':']) || word.chars().count() > 24)
                || word.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            {
                break;
            }
            words.push(word);
        }
        let joined = words.join(" ");
        let value: String = joined.chars().take(64).collect();
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    }
    title
        .and_then(|s| clean(s, false))
        .or_else(|| clean(task, true))
        .unwrap_or_else(|| "Agent task".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_fallback_and_legacy_are_bounded() {
        assert_eq!(
            agent_focus(Some("  Review auth flow\nsecret"), "other"),
            "Review auth flow"
        );
        assert_eq!(
            agent_focus(None, "Inspect parser /private/token=secret"),
            "Inspect parser"
        );
        assert_eq!(agent_focus(None, "https://secret.invalid"), "Agent task");
        assert_eq!(agent_focus(Some("  "), "Review parser"), "Review parser");
        assert_ne!(
            agent_focus(None, "Review auth"),
            agent_focus(None, "Review parser")
        );
        assert!(agent_focus(Some(&"界".repeat(100)), "x").chars().count() <= 64);
        assert_eq!(agent_focus(None, "\u{1b}[31m"), "Agent task");
        assert_eq!(
            agent_focus(Some("Review auth bad\u{202e}name"), "other"),
            "Review auth"
        );
        assert_eq!(agent_focus(Some("bad\u{202e}name"), "fine"), "fine");
        assert_eq!(agent_focus(None, "api_key=secret"), "Agent task");
    }

    #[test]
    fn explicit_titles_cannot_bypass_sensitive_token_guard() {
        for title in ["api_key=secret", "https://secret.invalid", "/private/token"] {
            assert_eq!(agent_focus(Some(title), "Inspect parser"), "Inspect parser");
            assert_eq!(agent_focus(Some(title), "api_key=secret"), "Agent task");
        }
        assert_eq!(
            agent_focus(Some("Review auth api_key=secret"), "other"),
            "Review auth"
        );
        assert_eq!(
            agent_focus(Some("Review authentication flow"), "other"),
            "Review authentication flow"
        );
        assert_eq!(agent_focus(Some("x"), "api_key=secret"), "x");
        assert_eq!(
            agent_focus(Some(&"界".repeat(25)), "Inspect parser"),
            "Inspect parser"
        );
    }
}
