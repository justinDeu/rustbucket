//! The subcommand arity table behind a pattern grant: the words a standing
//! approval of a shell command covers when the answer does not pin the exact
//! line. A subcommand is granted whole, so one approval of
//! `cargo nextest run -p a` answers every later `cargo nextest …` call and
//! still asks about `cargo nextest run; rm x` (a pattern rule is one plain
//! command: no pipes, redirects or subshells).
//!
//! The table is small on purpose. A program not in it offers the exact line
//! and the whole program only: its arguments are not subcommands, and a
//! positional prefix of them (`rm build`) would cover `rm build -rf ~`.
//! A line whose subcommand slot is an option offers the exact line only.

use crate::permissions::request::CommandFacts;

/// Programs whose first argument names a subcommand: a standing approval
/// covers the program and that word.
const SUBCOMMAND_PROGRAMS: &[&str] = &["git", "cargo", "just", "go", "kubectl", "docker"];

/// Two-word prefixes that behave like a program of their own: the word after
/// the pair names the subcommand a standing approval covers.
const TWO_WORD_PROGRAMS: &[(&str, &str)] =
    &[("npm", "run"), ("pnpm", "run"), ("docker", "compose")];

/// The words a pattern grant covers: a program and its subcommand words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandPattern {
    pub program: String,
    /// The subcommand words after the program, as the arity table read them.
    /// Empty when only the program was granted.
    pub args: Vec<String>,
    /// Whether the words may be granted as a prefix. False for a program the
    /// table does not know: only its exact line and the whole program are
    /// offered.
    pub vouched: bool,
}

impl CommandPattern {
    /// The same grant without the subcommand words: every plain command that
    /// starts with the program.
    pub fn program_only(&self) -> Self {
        Self {
            program: self.program.clone(),
            args: Vec::new(),
            vouched: true,
        }
    }
}

/// The pattern the arity table reads off one plain command, or `None` when
/// the subcommand slot is an option (`git -c alias.x=… x`, `cargo +nightly`,
/// `docker -H host …`): a global option changes what the next word means, so
/// no prefix of such a line says what it covers and only the exact line may
/// be granted. A program outside the table gets `vouched = false`: its
/// arguments are not subcommands, so only the exact line and the whole
/// program can be granted.
pub fn prefix_words(program: &str, args: &[String]) -> Option<CommandPattern> {
    // A two-word entry is narrower than the single-word one (`docker
    // compose` before `docker`), so it decides first.
    let subcommand_words = if two_word_prefix(program, args) {
        2
    } else if SUBCOMMAND_PROGRAMS.contains(&program) {
        1
    } else {
        return Some(CommandPattern {
            program: program.to_string(),
            args: Vec::new(),
            vouched: false,
        });
    };
    let words: Vec<String> = args.iter().take(subcommand_words).cloned().collect();
    if words.iter().any(|word| word.starts_with(['-', '+'])) {
        return None;
    }
    Some(CommandPattern {
        program: program.to_string(),
        args: words,
        vouched: true,
    })
}

/// Whether `args` opens with the second word of a two-word program entry.
fn two_word_prefix(program: &str, args: &[String]) -> bool {
    TWO_WORD_PROGRAMS.iter().any(|(known, second)| {
        *known == program && args.first().is_some_and(|first| first == second)
    })
}

/// The pattern a standing approval of this line covers, or `None` when the
/// table cannot vouch for it: the line must be one plain command, because a
/// list runs a second program the user never saw, and a glob or a redirect
/// makes the words or the effects unknown. Such lines keep the exact
/// command.
pub fn pattern_of(facts: &CommandFacts) -> Option<CommandPattern> {
    let [only] = facts.commands.as_slice() else {
        return None;
    };
    if only.has_glob || facts.has_redirect {
        return None;
    }
    prefix_words(&only.program, &only.args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::shell::analyze_shell_command;

    fn pattern(command: &str) -> CommandPattern {
        maybe_pattern(command).unwrap()
    }

    fn maybe_pattern(command: &str) -> Option<CommandPattern> {
        let facts = analyze_shell_command(command);
        let only = &facts.commands[0];
        prefix_words(&only.program, &only.args)
    }

    #[test]
    fn a_subcommand_program_takes_one_word() {
        for (command, program, subcommand) in [
            ("git status", "git", "status"),
            ("cargo nextest run -p a", "cargo", "nextest"),
            ("just build --offline", "just", "build"),
            ("go test ./x", "go", "test"),
            ("kubectl get pods", "kubectl", "get"),
            ("docker build -t x .", "docker", "build"),
        ] {
            assert_eq!(
                pattern(command),
                CommandPattern {
                    program: program.into(),
                    args: vec![subcommand.into()],
                    vouched: true,
                },
                "{command}"
            );
        }
    }

    #[test]
    fn a_two_word_program_takes_two_words() {
        for (command, program, subcommand) in [
            ("npm run build", "npm", "run build"),
            ("pnpm run test -- -u", "pnpm", "run test"),
            ("docker compose up -d", "docker", "compose up"),
        ] {
            assert_eq!(
                pattern(command),
                CommandPattern {
                    program: program.into(),
                    args: subcommand.split(' ').map(String::from).collect(),
                    vouched: true,
                },
                "{command}"
            );
        }
    }

    #[test]
    fn any_other_program_offers_no_prefix() {
        // `rm build` as a prefix would cover `rm build -rf ~`, and
        // `rg -n foo` would never match its own grant.
        for command in [
            "pytest tests/test_x.py -q",
            "rg -n foo src",
            "rm build",
            "make -n",
        ] {
            let got = pattern(command);
            assert!(got.args.is_empty() && !got.vouched, "{command}");
        }
    }

    #[test]
    fn an_option_in_the_subcommand_slot_offers_the_exact_line_only() {
        for command in [
            "git --no-pager push",
            "git -c alias.x=!sh x",
            "git -C /tmp log",
            "git --git-dir=/x log",
            "cargo +nightly build",
            "docker -H tcp://h ps",
            "docker compose -f x.yml up",
            "kubectl --context prod get pods",
        ] {
            assert_eq!(maybe_pattern(command), None, "{command}");
            assert!(pattern_of(&analyze_shell_command(command)).is_none());
        }
    }

    #[test]
    fn a_short_line_grants_the_words_it_has() {
        assert_eq!(
            pattern("cargo"),
            CommandPattern {
                program: "cargo".into(),
                args: Vec::new(),
                vouched: true,
            }
        );
        assert_eq!(
            pattern("npm run"),
            CommandPattern {
                program: "npm".into(),
                args: vec!["run".into()],
                vouched: true,
            }
        );
    }

    #[test]
    fn the_table_vouches_for_one_plain_command_only() {
        // `./...` is go's own wildcard, not a shell glob: the words are
        // literal and the pattern covers the subcommand.
        for vouched in [
            "cargo nextest run -p a",
            "git status",
            "echo hi",
            "go test ./...",
        ] {
            assert!(
                pattern_of(&analyze_shell_command(vouched)).is_some(),
                "{vouched}"
            );
        }
        // Lists run a second program the user never saw.
        assert!(pattern_of(&analyze_shell_command("cargo nextest run; rm x")).is_none());
        assert!(pattern_of(&analyze_shell_command("cargo test && cargo clippy")).is_none());
        assert!(pattern_of(&analyze_shell_command("cargo test | tee log")).is_none());
        // Expansions and redirects make the words or the effects unknown.
        assert!(pattern_of(&analyze_shell_command("rm *.log")).is_none());
        assert!(pattern_of(&analyze_shell_command("cargo build $(git rev-parse)")).is_none());
        assert!(pattern_of(&analyze_shell_command("cargo build > /dev/null")).is_none());
        assert!(pattern_of(&analyze_shell_command("cargo build > out.log")).is_none());
    }
}
