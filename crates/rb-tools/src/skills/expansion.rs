//! Shared skill-argument expansion.
//!
//! Both the client-facing slash-command path (`Engine::build_skill_invocation`)
//! and the agent-initiated `use_skill` tool need to substitute `$ARGUMENTS`
//! and `$1`..`$N` references in a skill body. This logic used to be copy-pasted
//! in `app/mod.rs` and `tools/use_skill.rs`; it lives here now so both call the
//! same implementation.

use super::Skill;

/// Expand a SKILL.md body for invocation, matching Claude Code's slash-command
/// argument syntax:
///
/// - `$ARGUMENTS` → the full raw argument string.
/// - `$1`, `$2`, … `$N` → the Nth positional argument (shell-split, quote
///   aware). A reference past the end of the supplied arguments expands to the
///   empty string.
///
/// When the body references neither `$ARGUMENTS` nor any positional `$N` but
/// the user passed arguments, the arguments are appended so they are never
/// silently dropped. `$0` and `$` followed by a non-digit/non-`ARGUMENTS` are
/// left verbatim.
pub fn expand_skill_prompt(body: &str, args: &str) -> String {
    let tokens = split_args(args);
    let mut out = String::with_capacity(body.len() + args.len());
    let mut referenced = false;
    let mut rest = body;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];

        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            out.push_str(args);
            referenced = true;
            rest = tail;
            continue;
        }

        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        // `$0` is not a positional reference; only `$1`+ are.
        if let Ok(n) = digits.parse::<usize>()
            && n >= 1
        {
            if let Some(tok) = tokens.get(n - 1) {
                out.push_str(tok);
            }
            referenced = true;
            rest = &after[digits.len()..];
            continue;
        }

        // A bare `$` (or `$0`, `$VAR`, …): emit it literally and move on.
        out.push('$');
        rest = after;
    }
    out.push_str(rest);

    if !referenced && !args.trim().is_empty() {
        format!("{}\n\n{}", out.trim_end(), args)
    } else {
        out
    }
}

/// Expand `$ARGUMENTS` and `$1`..`$N` references in a skill body, operating on
/// the `Skill` struct directly. Thin wrapper over [`expand_skill_prompt`].
pub fn expand_skill_args(skill: &Skill, args: &str) -> String {
    expand_skill_prompt(&skill.body, args)
}

/// Split a raw argument string into shell-like positional tokens. Single and
/// double quotes group whitespace and are stripped; everything else splits on
/// runs of whitespace. Used to resolve `$1`..`$N` references.
pub fn split_args(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut started = false;
    for ch in args.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                started = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if started {
                    tokens.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        tokens.push(cur);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_skill_prompt_cases() {
        for (what, body, args, expected) in [
            (
                "$ARGUMENTS takes the whole argument string",
                "Tell me about $ARGUMENTS in detail.",
                "cats",
                "Tell me about cats in detail.",
            ),
            (
                "every occurrence is replaced",
                "$ARGUMENTS then $ARGUMENTS again",
                "x",
                "x then x again",
            ),
            (
                "args with no placeholder are appended",
                "Summarize the topic.",
                "rust async",
                "Summarize the topic.\n\nrust async",
            ),
            (
                "no args leaves the body intact",
                "Just do the thing.",
                "",
                "Just do the thing.",
            ),
            (
                "blank args leave the body intact",
                "Just do the thing.",
                "   ",
                "Just do the thing.",
            ),
            (
                "an explicit placeholder with no args resolves to empty, not appended",
                "Context: $ARGUMENTS done",
                "",
                "Context:  done",
            ),
            (
                "positional arguments",
                "Review PR #$1 with priority $2 and assign to $3.",
                "456 high alice",
                "Review PR #456 with priority high and assign to alice.",
            ),
            (
                "a positional past the end is empty",
                "first=$1 second=$2 third=$3",
                "a b",
                "first=a second=b third=",
            ),
            (
                "a body that references $1 has consumed its args, so none are appended",
                "Just $1 please",
                "this that",
                "Just this please",
            ),
            (
                "$ARGUMENTS and positionals together",
                "all=[$ARGUMENTS] first=$1",
                "x y z",
                "all=[x y z] first=x",
            ),
            (
                "a quoted positional groups spaces",
                "title=$1 author=$2",
                "\"two words\" alice",
                "title=two words author=alice",
            ),
            (
                "$0 and a bare $ are literal",
                "cost is $0 and $ and $1",
                "5",
                "cost is $0 and $ and 5",
            ),
            (
                "a positional of two digits",
                "tenth=$10 first=$1",
                "a b c d e f g h i j",
                "tenth=j first=a",
            ),
        ] {
            assert_eq!(expand_skill_prompt(body, args), expected, "{what}");
        }
    }

    #[test]
    fn split_args_handles_quotes_and_whitespace() {
        assert_eq!(split_args("a  b   c"), vec!["a", "b", "c"]);
        assert_eq!(split_args("'one two' three"), vec!["one two", "three"]);
        assert_eq!(split_args("\"a b\" c"), vec!["a b", "c"]);
        assert_eq!(split_args("   "), Vec::<String>::new());
        assert_eq!(split_args("\"\" x"), vec!["", "x"]);
    }
}
