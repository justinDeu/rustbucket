//! Short human-readable strings derived from a transcript: the title a
//! session shows in lists and the preview of its last answer.

use rb_schema::session::SessionTitle;
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

/// Longest title shown for a session that has none, in characters.
pub const TITLE_MAX: usize = 80;
/// Longest first prompt kept for a session, in characters.
pub const FIRST_PROMPT_MAX: usize = 200;
/// Longest preview, in characters.
pub const PREVIEW_MAX: usize = 160;

/// Join the words of `text` with single spaces and cut the result to `max`
/// characters, ending with `...` when something was cut.
pub fn collapse(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut chars = 0;
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
            chars += 1;
        }
        out.push_str(word);
        chars += word.chars().count();
        // Past the limit already: the rest cannot change the result.
        if chars > max {
            break;
        }
    }
    if chars <= max {
        return out;
    }
    let cut: String = out.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", cut.trim_end())
}

/// The first user message as one line, cut to `max` characters. `None`
/// while the user has not said anything yet. A skill turn reads as the
/// invocation.
pub fn derive_first_prompt(messages: &[TranscriptMessage], max: usize) -> Option<String> {
    for message in messages.iter().filter(|m| matches!(m.role, Role::User)) {
        for block in &message.content {
            let prompt = match block {
                ContentBlock::Text { text } => collapse(text, max),
                ContentBlock::SkillInvocation { name, args, .. } => {
                    collapse(&format!("/{name} {args}"), max)
                }
                _ => continue,
            };
            if !prompt.is_empty() {
                return Some(prompt);
            }
        }
    }
    None
}

/// What to show for a session: its name, else the start of the first user
/// message, else a placeholder.
pub fn display_title(title: Option<&SessionTitle>, messages: &[TranscriptMessage]) -> String {
    title_or_prompt(
        title,
        derive_first_prompt(messages, TITLE_MAX)
            .as_deref()
            .unwrap_or(""),
    )
}

/// [`display_title`] from a first prompt already derived, as the index
/// keeps it.
pub fn title_or_prompt(title: Option<&SessionTitle>, first_prompt: &str) -> String {
    title
        .map(|t| t.text.trim())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .or_else(|| Some(collapse(first_prompt, TITLE_MAX)).filter(|p| !p.is_empty()))
        .unwrap_or_else(|| "(untitled)".to_string())
}

/// The start of the last thing the assistant said, on one line.
pub fn derive_preview(messages: &[TranscriptMessage]) -> String {
    for message in messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role, Role::Assistant))
    {
        let text: Vec<&str> = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !text.is_empty() {
            return collapse(&text.join(" "), PREVIEW_MAX);
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_joins_words_and_cuts_with_an_ellipsis() {
        assert_eq!(collapse("  a \n b\tc ", 20), "a b c");
        assert_eq!(collapse("alpha beta gamma", 12), "alpha bet...");
        assert_eq!(collapse("alpha beta", 10), "alpha beta");
        assert_eq!(collapse("", 10), "");
    }

    #[test]
    fn collapse_cuts_on_character_boundaries() {
        let long = "é".repeat(200);
        let out = collapse(&long, 10);
        assert_eq!(out.chars().count(), 10);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn first_prompt_is_the_first_user_message_on_one_line() {
        let messages = vec![
            TranscriptMessage::system_text("welcome"),
            TranscriptMessage::user_text("\n  fix the flaky   test\nmore detail below"),
            TranscriptMessage::user_text("second"),
        ];
        assert_eq!(
            derive_first_prompt(&messages, FIRST_PROMPT_MAX).as_deref(),
            Some("fix the flaky test more detail below")
        );
        assert_eq!(
            derive_first_prompt(&messages, 12).as_deref(),
            Some("fix the f...")
        );
    }

    #[test]
    fn first_prompt_of_a_skill_turn_is_the_invocation() {
        let messages = vec![TranscriptMessage::skill_invocation(
            "review",
            "main",
            "long body",
        )];
        assert_eq!(
            derive_first_prompt(&messages, FIRST_PROMPT_MAX).as_deref(),
            Some("/review main")
        );
    }

    #[test]
    fn no_user_text_means_no_first_prompt() {
        assert_eq!(derive_first_prompt(&[], FIRST_PROMPT_MAX), None);
        assert_eq!(display_title(None, &[]), "(untitled)");
        assert_eq!(
            display_title(Some(&SessionTitle::user("  ")), &[]),
            "(untitled)"
        );
    }

    #[test]
    fn an_explicit_title_wins_whoever_gave_it() {
        let messages = vec![TranscriptMessage::user_text("hello")];
        assert_eq!(
            display_title(Some(&SessionTitle::user("Release prep")), &messages),
            "Release prep"
        );
        assert_eq!(
            display_title(Some(&SessionTitle::auto("Fix the parser")), &messages),
            "Fix the parser"
        );
        assert_eq!(display_title(None, &messages), "hello");
    }

    #[test]
    fn preview_is_the_last_assistant_text() {
        let messages = vec![
            TranscriptMessage::assistant_text("first answer"),
            TranscriptMessage::user_text("and?"),
            TranscriptMessage::assistant_text("the\nsecond   answer"),
            TranscriptMessage::user_text("thanks"),
        ];
        assert_eq!(derive_preview(&messages), "the second answer");
        assert_eq!(derive_preview(&[]), "");
    }
}
