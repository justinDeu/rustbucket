//! A prompt command written as a Markdown file: `commands/<name>.md` in a
//! plugin. The front matter says how it is listed, and the body is the text
//! that goes to the model as the user's message, with `$ARGUMENTS` and
//! `$1`..`$9` replaced by what the user typed after the command.
//!
//! ```text
//! ---
//! description: Summarize a file
//! argument-hint: <path>
//! ---
//! Summarize $1 in three bullet points.
//! ```

use super::registry::CommandSpec;
use rb_tools::frontmatter;

/// The front matter keys the loader reads.
const KNOWN_KEYS: &[&str] = &["description", "argument-hint", "agent"];

/// A parsed prompt file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptCommand {
    pub spec: CommandSpec,
    pub body: String,
    /// What the loader did not act on, for a diagnostic.
    pub warnings: Vec<String>,
}

/// The longest description made from a body's first line.
const DESCRIPTION_CHARS: usize = 100;

/// Read a prompt file. A body with nothing in it is an error: the command
/// would send nothing.
pub fn parse_prompt_command(text: &str) -> Result<PromptCommand, String> {
    let doc = frontmatter::parse(text).map_err(|e| e.to_string())?;
    let body = doc.body.trim();
    if body.is_empty() {
        return Err("the body of the file is empty, so the command would send nothing".into());
    }
    let description = match doc.text("description") {
        Some(text) => text.to_string(),
        None => {
            // As Claude Code's commands do: the first line of the prompt.
            let line = body.lines().next().unwrap_or_default().trim();
            line.chars().take(DESCRIPTION_CHARS).collect()
        }
    };
    let mut warnings: Vec<String> = doc
        .unknown_keys(KNOWN_KEYS)
        .into_iter()
        .map(|key| format!("the front matter key `{key}` is not read"))
        .collect();
    if doc.fields.contains_key("agent") {
        warnings.push(
            "the front matter key `agent` is not acted on yet: the prompt goes to the session's \
             own agent"
                .to_string(),
        );
    }
    Ok(PromptCommand {
        spec: CommandSpec {
            description,
            arg_hint: doc.text("argument-hint").map(str::to_string),
            ..CommandSpec::default()
        },
        body: doc.body.trim_start_matches(['\r', '\n']).to_string(),
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_front_matter_lists_the_command_and_the_body_is_the_prompt() {
        let parsed = parse_prompt_command(
            "---\ndescription: Say hello\nargument-hint: <who>\n---\nHello $ARGUMENTS\n",
        )
        .unwrap();
        assert_eq!(parsed.spec.description, "Say hello");
        assert_eq!(parsed.spec.arg_hint.as_deref(), Some("<who>"));
        assert_eq!(parsed.body, "Hello $ARGUMENTS\n");
        assert!(parsed.warnings.is_empty());
    }

    #[test]
    fn a_file_without_front_matter_describes_itself_by_its_first_line() {
        let parsed = parse_prompt_command("\nReview the diff.\nBe brief.\n").unwrap();
        assert_eq!(parsed.spec.description, "Review the diff.");
        assert_eq!(parsed.body, "Review the diff.\nBe brief.\n");
    }

    #[test]
    fn unread_keys_are_warnings_and_an_empty_body_is_an_error() {
        let parsed = parse_prompt_command("---\nmodel: x\nagent: reviewer\n---\nGo.\n").unwrap();
        assert_eq!(parsed.warnings.len(), 2, "{:?}", parsed.warnings);
        assert!(parsed.warnings[0].contains("`model`"));
        assert!(parsed.warnings[1].contains("`agent`"));
        assert!(parse_prompt_command("---\ndescription: x\n---\n \n").is_err());
        assert!(parse_prompt_command("---\nbroken\n---\nbody").is_err());
    }
}
