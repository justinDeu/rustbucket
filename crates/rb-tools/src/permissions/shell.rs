//! Conservative analysis of a shell command line for the permission engine.
//!
//! This is not a shell parser. It lexes just enough POSIX shell (plus the
//! bash extensions `sh` commonly accepts) to answer two questions, and it
//! never guesses in the permissive direction:
//!
//! 1. Which operators does the line use: pipes, lists, redirections,
//!    substitutions? The `no_pipe` / `no_redirect` / `no_subshell` matcher
//!    flags read these.
//! 2. Is the line made only of *plain* commands, and what are their literal
//!    words? Read-only classification reads this, see
//!    [`CommandFacts::commands`].
//!
//! A plain command is a program and arguments written as literal text. Quotes
//! and backslashes are fine: they are removed the way the shell removes them,
//! so `find . '-delete'` yields the argument `-delete`. Anything that makes
//! the real arguments or effects unknowable makes the whole line opaque:
//! command and process substitution, parameter and arithmetic expansion,
//! brace expansion, `$'...'` quoting, redirection to a file, here-documents,
//! background jobs, grouping, assignments, reserved words, and comments. An
//! opaque line still gets operator facts, but no plain commands, so nothing
//! can be concluded about what it runs.

use crate::permissions::request::{CommandFacts, PlainCommand, ReadRedirect, ShellParseState};

/// Words that are shell syntax when they open a command. A line that uses one
/// is control flow, not a list of plain commands.
const RESERVED_WORDS: &[&str] = &[
    "!", "{", "}", "[[", "]]", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

/// The only file a plain command may redirect output to.
const NULL_DEVICE: &str = "/dev/null";

/// Paths bash opens as a network connection instead of a file, for input
/// redirection as much as for output (`< /dev/tcp/host/port`).
const NETWORK_PATHS: &[&str] = &["/dev/tcp/", "/dev/udp/"];

pub fn analyze_shell_command(command: &str) -> CommandFacts {
    let mut facts = CommandFacts {
        raw: command.to_string(),
        parse_state: ShellParseState::Invalid,
        program: None,
        args: Vec::new(),
        has_pipe: false,
        has_redirect: false,
        has_subshell: false,
        has_glob: false,
        classified: false,
        has_list: false,
        commands: Vec::new(),
        read_redirects: Vec::new(),
    };
    if command.trim().is_empty() {
        return facts;
    }

    let lexed = lex(command);
    let line = parse(lexed.tokens);

    facts.has_pipe = line.has_pipe;
    facts.has_list = line.has_list;
    facts.has_redirect = line.has_redirect;
    facts.has_subshell = lexed.has_subshell || line.has_subshell;
    facts.has_glob = line.has_glob;
    facts.program = line
        .parts
        .first()
        .and_then(|part| part.first())
        .map(|word| word.text.clone());

    if lexed.invalid {
        return facts;
    }

    let simple = line.parts.len() == 1
        && !facts.has_pipe
        && !facts.has_list
        && !facts.has_redirect
        && !facts.has_subshell;
    if simple {
        facts.parse_state = ShellParseState::Simple;
        facts.args = line.parts[0]
            .iter()
            .skip(1)
            .map(|word| word.text.clone())
            .collect();
    } else {
        facts.parse_state = ShellParseState::Compound;
    }

    facts.read_redirects = line.read_redirects;
    if !lexed.opaque && !line.opaque {
        facts.commands = line.parts.iter().map(|part| plain_command(part)).collect();
    }
    facts
}

/// Whether `cd <dir>` searches `$CDPATH`: it is set and the directory is not
/// absolute, `.`, `..` or under `./` or `../`.
fn cdpath_applies(dir: &str) -> bool {
    let set = std::env::var_os("CDPATH").is_some_and(|v| !v.is_empty());
    set && !(dir.starts_with('/')
        || dir == "."
        || dir == ".."
        || dir.starts_with("./")
        || dir.starts_with("../"))
}

/// Split a leading `cd <dir> && ` off a command line: the directory (with
/// quotes removed) and the rest of the line that runs there.
///
/// Only the plain form splits: one literal `cd`, one literal directory, then
/// `&&` and a command after it. Anything else stays whole — a `cd` chained
/// with `;` or `||`, a directory with a glob, a trailing `cd`, a line with
/// expansion or a comment — so the caller judges it as it would any other
/// command. Whether the directory is one the call may run in is the
/// caller's question (see `build_permission_request`): this only says what
/// the line asks for.
pub fn split_leading_cd(command: &str) -> Option<(String, String)> {
    let (lexed, chars) = lex_with_chars(command);
    if lexed.invalid || lexed.opaque {
        return None;
    }
    let tokens = &lexed.tokens;
    if tokens.len() < 4 {
        return None;
    }
    let Token::Word(program) = &tokens[0] else {
        return None;
    };
    if program.text != "cd" || program.has_glob {
        return None;
    }
    let Token::Word(dir) = &tokens[1] else {
        return None;
    };
    // `cd -` goes to $OLDPWD, not to a directory named "-". A CDPATH in the
    // environment re-roots a bare name, so such a line is no leading `cd`.
    if dir.text.is_empty() || dir.has_glob || dir.text.starts_with('-') {
        return None;
    }
    if cdpath_applies(&dir.text) {
        return None;
    }
    if !matches!(tokens[2], Token::AndAnd)
        || !matches!(&tokens[3], Token::Word(word) if !word.has_glob)
    {
        return None;
    }
    let tail: String = chars[lexed.starts[3]..].iter().collect();
    Some((dir.text.clone(), tail))
}

fn plain_command(words: &[Word]) -> PlainCommand {
    PlainCommand {
        program: words[0].text.clone(),
        args: words[1..].iter().map(|word| word.text.clone()).collect(),
        has_glob: words[1..].iter().any(|word| word.has_glob),
    }
}

/// A line's commands, grouped into pipelines, for the analyses that follow
/// data through a line ([`super::writes`]). Words are taken after quote
/// removal, as the shell reads them, and a word with an expansion is kept
/// as written.
#[derive(Debug, Default)]
pub(crate) struct LineStructure {
    /// The pipelines in order. A pipeline is the commands `|` joins: data
    /// flows from each to the next.
    pub pipelines: Vec<Vec<CommandParts>>,
}

/// One command of a [`LineStructure`].
#[derive(Debug, Default)]
pub(crate) struct CommandParts {
    pub words: Vec<String>,
    /// Targets of its output redirections (`>`, `>>`, `&>`, a `>&` to a
    /// name).
    pub writes: Vec<String>,
    /// Targets of its `<` redirections.
    pub reads: Vec<String>,
}

pub(crate) fn structure(command: &str) -> LineStructure {
    let lexed = lex(command);
    let mut line = LineStructure::default();
    let mut pipeline: Vec<CommandParts> = Vec::new();
    let mut current = CommandParts::default();
    let end_command = |current: &mut CommandParts, pipeline: &mut Vec<CommandParts>| {
        let done = std::mem::take(current);
        if !done.words.is_empty() || !done.writes.is_empty() || !done.reads.is_empty() {
            pipeline.push(done);
        }
    };
    let mut tokens = lexed.tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            Token::Word(word) => current.words.push(word.text),
            Token::Redirect(kind) => {
                // A descriptor number glued to the operator (`2>`) is not a
                // word of the command.
                if current
                    .words
                    .last()
                    .is_some_and(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit()))
                {
                    current.words.pop();
                }
                let Some(Token::Word(target)) = tokens.next_if(|t| matches!(t, Token::Word(_)))
                else {
                    continue;
                };
                match kind {
                    Redirect::Write => current.writes.push(target.text),
                    Redirect::Dup
                        if target.text != "-"
                            && !target.text.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        current.writes.push(target.text);
                    }
                    Redirect::Read => current.reads.push(target.text),
                    Redirect::Dup | Redirect::Other => {}
                }
            }
            Token::Pipe => end_command(&mut current, &mut pipeline),
            Token::Paren => {
                end_command(&mut current, &mut pipeline);
                if !pipeline.is_empty() {
                    line.pipelines.push(std::mem::take(&mut pipeline));
                }
            }
            Token::OrOr | Token::AndAnd | Token::Semi | Token::Newline | Token::Background => {
                end_command(&mut current, &mut pipeline);
                if !pipeline.is_empty() {
                    line.pipelines.push(std::mem::take(&mut pipeline));
                }
            }
        }
    }
    end_command(&mut current, &mut pipeline);
    if !pipeline.is_empty() {
        line.pipelines.push(pipeline);
    }
    line
}

// ── Lexer ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
struct Word {
    /// Text after quote removal.
    text: String,
    /// Contains an unquoted `*`, `?` or `[`.
    has_glob: bool,
    /// Unquoted digits only. Directly before a redirection operator this is
    /// a file descriptor (`2>`), not an argument.
    bare_digits: bool,
    /// A `<` or `>` ended the word with no blank in between.
    glued: bool,
    /// The word starts with an unquoted `~`, which the shell expands.
    tilde: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Redirect {
    /// `>`, `>>`, `>|`, `&>`, `&>>`: writes the target.
    Write,
    /// `<`: reads the target.
    Read,
    /// `>&`, `<&`: duplicates or closes a descriptor when the target is a
    /// number or `-`. With any other target bash writes a file.
    Dup,
    /// Here-documents, here-strings and `<>`.
    Other,
}

#[derive(Debug)]
enum Token {
    Word(Word),
    Pipe,
    OrOr,
    AndAnd,
    Semi,
    Newline,
    Background,
    Paren,
    Redirect(Redirect),
}

#[derive(Default)]
struct WordBuilder {
    text: String,
    has_glob: bool,
    /// Some character came from quotes or a backslash escape.
    quoted: bool,
    /// An unquoted `{` was seen: a later unquoted `,` or `..` is brace
    /// expansion.
    brace: bool,
    /// The first character was an unquoted `~`.
    tilde: bool,
}

#[derive(Default)]
struct Lexer {
    tokens: Vec<Token>,
    /// Where each token's first character sits in the joined character
    /// stream, parallel to `tokens`. Only [`split_leading_cd`] reads it.
    starts: Vec<usize>,
    /// Where the pending word began.
    word_start: usize,
    word: Option<WordBuilder>,
    has_subshell: bool,
    /// Something outside the plain subset was seen.
    opaque: bool,
    /// The line does not lex: an unterminated quote or a trailing backslash.
    invalid: bool,
}

impl Lexer {
    fn word(&mut self) -> &mut WordBuilder {
        self.word.get_or_insert_with(WordBuilder::default)
    }

    /// Append a character the shell reads unquoted.
    fn literal(&mut self, c: char) {
        let word = self.word();
        if c == '~' && word.text.is_empty() && !word.quoted {
            word.tilde = true;
        }
        word.text.push(c);
    }

    /// Append a character protected by quotes or a backslash.
    fn quoted(&mut self, c: char) {
        let word = self.word();
        word.quoted = true;
        word.text.push(c);
    }

    fn end_word(&mut self, glued: bool) {
        if let Some(word) = self.word.take() {
            let bare_digits = !word.quoted
                && !word.text.is_empty()
                && word.text.bytes().all(|b| b.is_ascii_digit());
            self.tokens.push(Token::Word(Word {
                text: word.text,
                has_glob: word.has_glob,
                bare_digits,
                glued,
                tilde: word.tilde,
            }));
            self.starts.push(self.word_start);
        }
    }

    /// `at` is where the operator's first character sits.
    fn operator(&mut self, token: Token, at: usize) {
        self.end_word(false);
        self.tokens.push(token);
        self.starts.push(at);
    }

    fn redirect(&mut self, kind: Redirect, at: usize) {
        self.end_word(true);
        self.tokens.push(Token::Redirect(kind));
        self.starts.push(at);
    }

    /// A `$` was read. Flags whatever expansion the next character starts;
    /// a `$` followed by anything else is a literal dollar sign.
    fn dollar(&mut self, next: Option<char>, in_double_quotes: bool) {
        match next {
            Some('(') => {
                self.has_subshell = true;
                self.opaque = true;
            }
            // `$'...'` (ANSI-C quoting can spell any character) and `$"..."`
            // only exist outside double quotes.
            Some('\'' | '"') if !in_double_quotes => self.opaque = true,
            Some(c) if starts_expansion(c) => self.opaque = true,
            _ => {}
        }
    }
}

/// Whether `$` followed by `c` begins a parameter or arithmetic expansion.
fn starts_expansion(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '_' | '{' | '[' | '@' | '*' | '#' | '?' | '-' | '$' | '!')
}

/// Remove line continuations: a backslash-newline pair vanishes before the
/// shell splits anything into tokens, everywhere except inside single
/// quotes. It has to happen first here too. Handled later, `$\<newline>{x}`
/// would read as a literal `$` followed by `{x}` when the shell sees `${x}`,
/// and `|\<newline>|` as two pipes when the shell sees `||`.
fn join_continued_lines(command: &str) -> Vec<char> {
    let mut out = Vec::with_capacity(command.len());
    let mut chars = command.chars();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        if in_single {
            in_single = c != '\'';
            out.push(c);
            continue;
        }
        match c {
            '\\' => match chars.next() {
                Some('\n') => {}
                // Any other escaped character stays, and is skipped so an
                // escaped quote or backslash is not read as a live one.
                Some(escaped) => {
                    out.push(c);
                    out.push(escaped);
                }
                None => out.push(c),
            },
            '\'' if !in_double => {
                in_single = true;
                out.push(c);
            }
            '"' => {
                in_double = !in_double;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn lex(command: &str) -> Lexer {
    lex_with_chars(command).0
}

/// Lex `command` and keep the joined character stream, so a token's text can
/// be found where it sat in the line.
fn lex_with_chars(command: &str) -> (Lexer, Vec<char>) {
    let chars = join_continued_lines(command);
    let mut lx = Lexer::default();
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let at = i;
        let begins_word = lx.word.is_none();
        i += 1;
        match c {
            ' ' | '\t' => lx.end_word(false),
            '\n' => lx.operator(Token::Newline, at),
            '\\' => match next {
                Some(escaped) => {
                    lx.quoted(escaped);
                    i += 1;
                }
                None => lx.invalid = true,
            },
            '\'' => {
                lx.word().quoted = true;
                loop {
                    match chars.get(i).copied() {
                        None => {
                            lx.invalid = true;
                            break;
                        }
                        Some('\'') => {
                            i += 1;
                            break;
                        }
                        Some(inner) => {
                            lx.quoted(inner);
                            i += 1;
                        }
                    }
                }
            }
            '"' => i = lex_double_quoted(&mut lx, &chars, i),
            '`' => {
                lx.has_subshell = true;
                lx.opaque = true;
                lx.literal(c);
            }
            '$' => {
                lx.dollar(next, false);
                lx.literal(c);
            }
            '|' => {
                if next == Some('|') {
                    i += 1;
                    lx.operator(Token::OrOr, at);
                } else {
                    lx.operator(Token::Pipe, at);
                }
            }
            '&' => match next {
                Some('&') => {
                    i += 1;
                    lx.operator(Token::AndAnd, at);
                }
                // `&>` and `&>>` send both output streams to the target.
                Some('>') => {
                    i += 1;
                    if chars.get(i) == Some(&'>') {
                        i += 1;
                    }
                    lx.end_word(false);
                    lx.tokens.push(Token::Redirect(Redirect::Write));
                    lx.starts.push(at);
                }
                _ => lx.operator(Token::Background, at),
            },
            ';' => lx.operator(Token::Semi, at),
            '(' | ')' => lx.operator(Token::Paren, at),
            '>' => match next {
                Some('>' | '|') => {
                    i += 1;
                    lx.redirect(Redirect::Write, at);
                }
                Some('&') => {
                    i += 1;
                    lx.redirect(Redirect::Dup, at);
                }
                _ => lx.redirect(Redirect::Write, at),
            },
            '<' => match next {
                Some('<' | '>') => {
                    i += 1;
                    lx.redirect(Redirect::Other, at);
                }
                Some('&') => {
                    i += 1;
                    lx.redirect(Redirect::Dup, at);
                }
                _ => lx.redirect(Redirect::Read, at),
            },
            // A comment runs to the end of the line. The shell ignores it,
            // but skipping text is exactly where a lexer and a shell can
            // disagree, so a line with a comment is never plain.
            '#' if lx.word.is_none() => {
                lx.opaque = true;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '*' | '?' | '[' => {
                lx.literal(c);
                lx.word().has_glob = true;
            }
            '{' => {
                lx.literal(c);
                lx.word().brace = true;
            }
            ',' => {
                if lx.word().brace {
                    lx.opaque = true;
                }
                lx.literal(c);
            }
            '.' => {
                if next == Some('.') && lx.word().brace {
                    lx.opaque = true;
                }
                lx.literal(c);
            }
            // A carriage return is an ordinary character to the shell, which
            // is never what the author of the command meant.
            '\r' => {
                lx.opaque = true;
                lx.literal(c);
            }
            _ => lx.literal(c),
        }
        // A word never begins and ends in the same iteration: one character
        // is consumed per turn, and a word ends where whitespace or an
        // operator does, which is a later turn.
        if begins_word && lx.word.is_some() {
            lx.word_start = at;
        }
    }
    lx.end_word(false);
    (lx, chars)
}

/// Lex the inside of a double-quoted string starting at `chars[i]`. Returns
/// the index after the closing quote.
fn lex_double_quoted(lx: &mut Lexer, chars: &[char], mut i: usize) -> usize {
    lx.word().quoted = true;
    loop {
        let Some(c) = chars.get(i).copied() else {
            lx.invalid = true;
            return i;
        };
        let next = chars.get(i + 1).copied();
        i += 1;
        match c {
            '"' => return i,
            '\\' => match next {
                // Inside double quotes a backslash only escapes these.
                Some(escaped @ ('$' | '`' | '"' | '\\')) => {
                    lx.quoted(escaped);
                    i += 1;
                }
                Some(_) => lx.quoted('\\'),
                None => {
                    lx.invalid = true;
                    return i;
                }
            },
            // Substitution and expansion stay live inside double quotes.
            '`' => {
                lx.has_subshell = true;
                lx.opaque = true;
                lx.quoted(c);
            }
            '$' => {
                lx.dollar(next, true);
                lx.quoted(c);
            }
            _ => lx.quoted(c),
        }
    }
}

// ── Parser ──────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Line {
    /// The words of each command, in order. Never contains an empty command.
    parts: Vec<Vec<Word>>,
    has_pipe: bool,
    has_list: bool,
    has_redirect: bool,
    has_subshell: bool,
    has_glob: bool,
    opaque: bool,
    read_redirects: Vec<ReadRedirect>,
}

fn parse(tokens: Vec<Token>) -> Line {
    let mut line = Line::default();
    let mut current: Vec<Word> = Vec::new();
    // A newline ended a command. It only chains commands if another follows.
    let mut after_newline = false;
    // The last operator still needs a command to its right.
    let mut dangling = false;

    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            Token::Word(word) => {
                if current.is_empty() && after_newline {
                    line.has_list = true;
                    after_newline = false;
                }
                dangling = false;
                line.has_glob |= word.has_glob;
                current.push(word);
            }
            Token::Redirect(kind) => {
                line.has_redirect = true;
                if current.last().is_some_and(|w| w.bare_digits && w.glued) {
                    current.pop();
                }
                let target = match tokens.next_if(|t| matches!(t, Token::Word(_))) {
                    Some(Token::Word(word)) => Some(word),
                    _ => None,
                };
                if !redirect_is_harmless(kind, target.as_ref()) {
                    line.opaque = true;
                }
                if let (Redirect::Read, Some(target)) = (kind, target.as_ref()) {
                    line.read_redirects.push(ReadRedirect {
                        path: target.text.clone(),
                        tilde: target.tilde,
                    });
                }
            }
            Token::Pipe | Token::OrOr | Token::AndAnd => {
                match token {
                    Token::Pipe => line.has_pipe = true,
                    // `has_pipe` has always been set for `||`; matchers with
                    // `no_pipe` relied on it, so it stays.
                    Token::OrOr => {
                        line.has_pipe = true;
                        line.has_list = true;
                    }
                    _ => line.has_list = true,
                }
                if current.is_empty() {
                    line.opaque = true;
                } else {
                    line.parts.push(std::mem::take(&mut current));
                }
                dangling = true;
                after_newline = false;
            }
            Token::Semi => {
                line.has_list = true;
                if current.is_empty() {
                    line.opaque = true;
                } else {
                    line.parts.push(std::mem::take(&mut current));
                }
                after_newline = false;
            }
            // A newline after `|`, `&&` or `||` continues the list, and a
            // blank line does nothing.
            Token::Newline => {
                if !current.is_empty() {
                    line.parts.push(std::mem::take(&mut current));
                    after_newline = true;
                }
            }
            Token::Background => {
                line.has_list = true;
                line.opaque = true;
                if !current.is_empty() {
                    line.parts.push(std::mem::take(&mut current));
                }
            }
            Token::Paren => {
                line.has_subshell = true;
                line.opaque = true;
            }
        }
    }
    if !current.is_empty() {
        line.parts.push(current);
    } else if dangling {
        line.opaque = true;
    }

    if line.parts.is_empty() {
        line.opaque = true;
    }
    for part in &line.parts {
        let first = part[0].text.as_str();
        if RESERVED_WORDS.contains(&first) || is_assignment(first) {
            line.opaque = true;
        }
    }
    line
}

/// Whether a redirection can only read, discard, or reroute between open
/// descriptors. Everything else may create or overwrite a file.
fn redirect_is_harmless(kind: Redirect, target: Option<&Word>) -> bool {
    let Some(target) = target else {
        return false;
    };
    if target.has_glob {
        return false;
    }
    match kind {
        Redirect::Write => target.text == NULL_DEVICE,
        Redirect::Read => {
            !target.text.is_empty() && !NETWORK_PATHS.iter().any(|path| target.text.contains(path))
        }
        Redirect::Dup => {
            target.text == "-"
                || (!target.text.is_empty() && target.text.bytes().all(|b| b.is_ascii_digit()))
        }
        Redirect::Other => false,
    }
}

/// `NAME=value` or `NAME+=value` in command position sets a variable for the
/// command (`GIT_EXTERNAL_DIFF=x git diff`) instead of naming a program.
pub(crate) fn is_assignment(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    let name = &word[..eq];
    let name = name.strip_suffix('+').unwrap_or(name);
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::request::ShellParseState;

    /// The plain commands of a line as `program arg arg` strings.
    fn plain(command: &str) -> Vec<String> {
        analyze_shell_command(command)
            .commands
            .iter()
            .map(|c| {
                let mut words = vec![c.program.clone()];
                words.extend(c.args.iter().cloned());
                words.join(" ")
            })
            .collect()
    }

    fn assert_opaque(command: &str) {
        let facts = analyze_shell_command(command);
        assert!(
            facts.commands.is_empty(),
            "{command:?} must not decompose into plain commands, got {:?}",
            facts.commands
        );
    }

    #[test]
    fn simple_command_extracts_program_and_args() {
        let facts = analyze_shell_command("cargo test --workspace");

        assert_eq!(facts.parse_state, ShellParseState::Simple);
        assert_eq!(facts.program.as_deref(), Some("cargo"));
        assert_eq!(facts.args, vec!["test", "--workspace"]);
        assert!(!facts.has_pipe);
        assert!(!facts.has_redirect);
        assert_eq!(facts.commands.len(), 1);
        assert_eq!(facts.commands[0].program, "cargo");
        assert_eq!(facts.commands[0].args, vec!["test", "--workspace"]);
    }

    #[test]
    fn pipe_marks_command_compound() {
        let facts = analyze_shell_command("cargo test | tee out.txt");

        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_pipe);
        assert_eq!(facts.program.as_deref(), Some("cargo"));
    }

    #[test]
    fn redirect_marks_command_compound() {
        let facts = analyze_shell_command("echo hi > file.txt");

        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_redirect);
    }

    #[test]
    fn empty_and_whitespace_only_input_return_invalid() {
        for command in ["", "   "] {
            let facts = analyze_shell_command(command);
            assert_eq!(facts.parse_state, ShellParseState::Invalid, "{command:?}");
            assert_eq!(facts.program, None, "{command:?}");
        }
    }

    #[test]
    fn and_and_marks_compound_not_pipe() {
        let facts = analyze_shell_command("cargo build && cargo test");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(!facts.has_pipe);
        assert!(facts.has_list);
    }

    #[test]
    fn or_or_marks_compound() {
        // `||` contains `|`, so has_pipe is true — that's the implementation's
        // character-scan behaviour. Compound is what matters here.
        let facts = analyze_shell_command("cargo build || echo failed");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_list);
    }

    #[test]
    fn semicolon_marks_compound_without_pipe_redirect_subshell() {
        let facts = analyze_shell_command("echo a; echo b");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(!facts.has_pipe);
        assert!(!facts.has_redirect);
        assert!(!facts.has_subshell);
        assert!(facts.has_list);
    }

    #[test]
    fn command_substitution_marks_compound_and_sets_subshell() {
        for command in ["echo $(whoami)", "echo `whoami`"] {
            let facts = analyze_shell_command(command);
            assert_eq!(facts.parse_state, ShellParseState::Compound, "{command}");
            assert!(facts.has_subshell, "{command}");
        }
    }

    #[test]
    fn each_glob_character_sets_has_glob() {
        for command in ["ls *.rs", "ls file?.txt", "ls [abc].txt"] {
            let facts = analyze_shell_command(command);
            assert_eq!(facts.parse_state, ShellParseState::Simple, "{command}");
            assert!(facts.has_glob, "{command}");
        }
    }

    #[test]
    fn quoted_glob_is_not_a_glob() {
        // The shell passes a quoted pattern through untouched, so the
        // argument is known.
        let facts = analyze_shell_command("find . -name '*.rs'");
        assert!(!facts.has_glob);
        assert_eq!(facts.args, vec![".", "-name", "*.rs"]);
    }

    #[test]
    fn an_operator_inside_quotes_is_a_literal_argument() {
        // A quoted `|` is not a pipe: misclassifying it as Compound yields an
        // over-broad program-only allow rule for `echo`. Single quotes also
        // keep `$(...)` and backticks literal. Arguments are what the program
        // receives, so the quotes are gone.
        for (command, args) in [
            (r#"echo "a|b""#, "a|b"),
            ("echo 'a|b'", "a|b"),
            (r#"echo "a>b<c""#, "a>b<c"),
            (r#"echo "a;b""#, "a;b"),
            (r#"echo "a && b""#, "a && b"),
            ("echo '$(whoami)'", "$(whoami)"),
            ("echo '`whoami`'", "`whoami`"),
            // A backslash-escaped operator is literal too.
            (r"echo a\|b", "a|b"),
        ] {
            let facts = analyze_shell_command(command);
            assert_eq!(facts.parse_state, ShellParseState::Simple, "{command}");
            assert!(!facts.has_pipe, "{command}");
            assert!(!facts.has_redirect, "{command}");
            assert!(!facts.has_subshell, "{command}");
            assert!(!facts.has_list, "{command}");
            assert_eq!(facts.program.as_deref(), Some("echo"), "{command}");
            assert_eq!(facts.args, vec![args], "{command}");
        }
    }

    #[test]
    fn operator_outside_quotes_still_compound_with_quoted_arg() {
        // A real pipe after a quoted argument must still be detected, and the
        // program must be extracted as the token before the operator.
        let facts = analyze_shell_command(r#"echo "a|b" | cat"#);
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_pipe);
        assert_eq!(facts.program.as_deref(), Some("echo"));
    }

    #[test]
    fn redirect_only_no_program_prefix_is_compound() {
        // A command starting with a redirect has no program before the operator.
        // Current behaviour: Compound parse state, program is None.
        // This is a regression pin — policy is "compound = best-effort".
        let facts = analyze_shell_command("> foo");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert_eq!(facts.program, None);
        assert_opaque("> foo");
    }

    // ── quote removal: arguments are what the program receives ─────────────

    #[test]
    fn quoting_cannot_hide_an_argument() {
        // Every spelling below runs `find . -delete`. A matcher that
        // compared raw tokens would miss all but the first.
        for command in [
            "find . -delete",
            "find . '-delete'",
            r#"find . "-delete""#,
            r#"find . -del""ete"#,
            r"find . -\delete",
            "find . -de'le'te",
        ] {
            assert_eq!(plain(command), vec!["find . -delete"], "{command}");
        }
    }

    #[test]
    fn quoting_cannot_hide_the_program() {
        assert_eq!(plain(r"r\m -rf x"), vec!["rm -rf x"]);
        assert_eq!(plain(r#""rm" -rf x"#), vec!["rm -rf x"]);
    }

    #[test]
    fn empty_quotes_are_an_empty_argument() {
        let facts = analyze_shell_command("ls ''");
        assert_eq!(facts.args, vec![""]);
    }

    #[test]
    fn backslash_in_double_quotes_only_escapes_special_characters() {
        let facts = analyze_shell_command(r#"rg "a\.b\\c\"d""#);
        assert_eq!(facts.args, vec![r#"a\.b\c"d"#]);
    }

    #[test]
    fn line_continuation_joins_lines() {
        let facts = analyze_shell_command("ls \\\n -la");
        assert_eq!(facts.parse_state, ShellParseState::Simple);
        assert_eq!(facts.args, vec!["-la"]);

        // Inside a word too: this runs `rm`.
        assert_eq!(plain("r\\\nm x"), vec!["rm x"]);
    }

    // ── command separators ─────────────────────────────────────────────────

    #[test]
    fn newline_separates_commands() {
        let facts = analyze_shell_command("ls\nrm -rf x");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_list);
        assert_eq!(plain("ls\nrm -rf x"), vec!["ls", "rm -rf x"]);
    }

    #[test]
    fn trailing_newline_and_blank_lines_do_not_chain() {
        let facts = analyze_shell_command("ls -la\n\n");
        assert_eq!(facts.parse_state, ShellParseState::Simple);
        assert!(!facts.has_list);
        assert_eq!(plain("ls -la\n\n"), vec!["ls -la"]);
    }

    #[test]
    fn every_list_operator_yields_each_command() {
        assert_eq!(plain("ls; rm x"), vec!["ls", "rm x"]);
        assert_eq!(plain("ls && rm x"), vec!["ls", "rm x"]);
        assert_eq!(plain("ls || rm x"), vec!["ls", "rm x"]);
        assert_eq!(plain("ls | xargs rm"), vec!["ls", "xargs rm"]);
        assert_eq!(plain("ls;rm x"), vec!["ls", "rm x"]);
        assert_eq!(plain("ls|xargs rm"), vec!["ls", "xargs rm"]);
        assert_eq!(
            plain("cd src && git log --oneline | head -5"),
            vec!["cd src", "git log --oneline", "head -5"]
        );
    }

    #[test]
    fn newline_after_an_operator_continues_the_list() {
        assert_eq!(plain("ls |\n wc -l"), vec!["ls", "wc -l"]);
        assert_eq!(plain("ls &&\n pwd"), vec!["ls", "pwd"]);
    }

    #[test]
    fn trailing_semicolon_is_one_command() {
        assert_eq!(plain("ls;"), vec!["ls"]);
    }

    #[test]
    fn incomplete_lists_are_opaque() {
        for command in [
            "ls |",
            "ls &&",
            "ls ||",
            "; ls",
            "ls ;; pwd",
            "| ls",
            "&& ls",
        ] {
            assert_opaque(command);
        }
    }

    #[test]
    fn background_job_is_opaque() {
        let facts = analyze_shell_command("ls & rm -rf x");
        assert_eq!(facts.parse_state, ShellParseState::Compound);
        assert!(facts.has_list);
        assert_opaque("ls & rm -rf x");
        assert_opaque("sleep 100 &");
    }

    // ── substitution and expansion ─────────────────────────────────────────

    #[test]
    fn command_substitution_in_double_quotes_is_detected() {
        // Double quotes do not stop command substitution.
        let facts = analyze_shell_command(r#"ls "$(rm -rf x)""#);
        assert!(facts.has_subshell);
        assert_ne!(facts.parse_state, ShellParseState::Simple);
        assert_opaque(r#"ls "$(rm -rf x)""#);

        let facts = analyze_shell_command(r#"ls "`rm -rf x`""#);
        assert!(facts.has_subshell);
        assert_opaque(r#"ls "`rm -rf x`""#);
    }

    #[test]
    fn substitution_and_grouping_are_opaque() {
        for command in [
            "ls $(rm x)",
            "ls `rm x`",
            "diff <(ls a) <(ls b)",
            "ls >(tee x)",
            "(ls)",
            "(cd x && ls)",
            "echo $((1 + 1))",
        ] {
            let facts = analyze_shell_command(command);
            assert!(facts.has_subshell, "{command}");
            assert_opaque(command);
        }
    }

    #[test]
    fn parameter_expansion_is_opaque() {
        // `${x:--delete}` expands to `-delete` when x is unset, so the
        // arguments of a line with any expansion are unknown.
        for command in [
            "find . ${x:--delete}",
            "cat $HOME/.bashrc",
            "ls $1",
            "ls $@",
            "ls $?",
            r#"cat "$HOME/x""#,
            r#"ls "${HOME}""#,
            "echo $[1+1]",
        ] {
            assert_opaque(command);
        }
    }

    #[test]
    fn dollar_that_starts_nothing_is_literal() {
        // Regex anchors are the common case.
        assert_eq!(plain(r#"rg "foo$" src"#), vec!["rg foo$ src"]);
        assert_eq!(plain(r#"rg "a$|b$""#), vec!["rg a$|b$"]);
        assert_eq!(plain("rg 'x$HOME'"), vec!["rg x$HOME"]);
        assert_eq!(plain(r#"rg "\$HOME""#), vec!["rg $HOME"]);
        assert_eq!(plain(r"rg \$HOME"), vec!["rg $HOME"]);
        assert_eq!(plain("rg foo$"), vec!["rg foo$"]);
    }

    #[test]
    fn ansi_c_and_locale_quoting_are_opaque() {
        // `$'\x2ddelete'` is `-delete`.
        assert_opaque(r"find . $'\x2ddelete'");
        assert_opaque(r#"ls $"x""#);
    }

    #[test]
    fn brace_expansion_is_opaque() {
        // bash expands `-{delete,print}` to `-delete -print`.
        assert_opaque("find . -{delete,print}");
        assert_opaque("find . -del{ete,}");
        assert_opaque("ls file{1..3}");
        // Braces that expand nothing are literal, as in git revisions.
        assert_eq!(plain("git log HEAD@{1}"), vec!["git log HEAD@{1}"]);
        assert_eq!(
            plain("git stash show stash@{0}"),
            vec!["git stash show stash@{0}"]
        );
        assert_eq!(plain("ls '{a,b}'"), vec!["ls {a,b}"]);
    }

    // ── redirection ────────────────────────────────────────────────────────

    #[test]
    fn redirect_to_a_file_is_opaque() {
        for command in [
            "ls > out.txt",
            "ls >> out.txt",
            "ls >| out.txt",
            "ls 2> err.txt",
            "ls &> all.txt",
            "ls &>> all.txt",
            "ls >& all.txt",
            "ls <> rw.txt",
            "ls >out.txt",
            "ls > /dev/null/x",
            "ls > '/dev/nul'l.txt",
            "ls >",
        ] {
            let facts = analyze_shell_command(command);
            assert!(facts.has_redirect, "{command}");
            assert_opaque(command);
        }
    }

    #[test]
    fn network_paths_are_not_files() {
        // Bash connects to host:port for these, so reading one is not
        // harmless even though a plain `< file` is.
        for command in [
            "cat < /dev/tcp/127.0.0.1/80",
            "cat </dev/tcp/example.com/443",
            "cat </dev/udp/127.0.0.1/53",
            "cat 3< /dev/tcp/127.0.0.1/80",
            "cat < '/dev/tcp/127.0.0.1/80'",
            "cat < /dev/\\tcp/127.0.0.1/80",
        ] {
            let facts = analyze_shell_command(command);
            assert!(facts.has_redirect, "{command}");
            assert_opaque(command);
        }
        // An ordinary file, or a path that only looks similar, still reads.
        assert_eq!(plain("cat < /dev/tty0"), vec!["cat"]);
        assert_eq!(plain("cat < /etc/dev/tcpdump"), vec!["cat"]);
    }

    #[test]
    fn here_documents_and_strings_are_opaque() {
        assert_opaque("cat <<EOF\nhi\nEOF");
        assert_opaque("cat <<-EOF\nhi\nEOF");
        assert_opaque("cat <<< hi");
    }

    #[test]
    fn discarding_and_rerouting_output_stays_plain() {
        for (command, expected) in [
            ("ls 2>/dev/null", "ls"),
            ("ls 2> /dev/null", "ls"),
            ("ls >/dev/null", "ls"),
            ("ls >>/dev/null", "ls"),
            ("ls &>/dev/null", "ls"),
            ("ls -la 2>&1", "ls -la"),
            ("ls 2>&1 -la", "ls -la"),
            ("ls >&2", "ls"),
            ("ls 2>&-", "ls"),
            ("ls > \"/dev/null\"", "ls"),
            ("wc -l < Cargo.toml", "wc -l"),
            ("2>/dev/null ls", "ls"),
        ] {
            let facts = analyze_shell_command(command);
            assert!(facts.has_redirect, "{command}");
            // Any redirection still makes the line Compound, so matchers
            // with `no_redirect` keep rejecting it.
            assert_eq!(facts.parse_state, ShellParseState::Compound, "{command}");
            assert_eq!(plain(command), vec![expected], "{command}");
        }
    }

    #[test]
    fn a_number_is_a_descriptor_only_when_glued_to_the_operator() {
        // `ls 2 >/dev/null` lists a file named `2`.
        assert_eq!(plain("ls 2 >/dev/null"), vec!["ls 2"]);
        assert_eq!(plain("ls 2>/dev/null"), vec!["ls"]);
        // A quoted number is an argument.
        assert_eq!(plain("ls '2'>/dev/null"), vec!["ls 2"]);
    }

    #[test]
    fn plain_pipeline_with_discarded_stderr() {
        assert_eq!(
            plain("find . -name x 2>/dev/null | head -3"),
            vec!["find . -name x", "head -3"]
        );
    }

    // ── other syntax ───────────────────────────────────────────────────────

    #[test]
    fn assignment_prefix_is_opaque() {
        assert_opaque("GIT_EXTERNAL_DIFF=evil git diff");
        assert_opaque("FOO=bar");
        assert_opaque("PATH+=:x ls");
        // An argument that merely contains `=` is fine.
        assert_eq!(plain("ls --color=auto"), vec!["ls --color=auto"]);
        assert_eq!(plain("ls FOO=bar"), vec!["ls FOO=bar"]);
    }

    #[test]
    fn reserved_words_are_opaque() {
        for command in [
            "if true; then rm x; fi",
            "for f in a b; do rm $f; done",
            "while true; do ls; done",
            "! ls",
            "time ls",
            "{ ls; }",
            "[[ -f x ]] && cat x",
            "ls; { rm x; }",
            "f() { rm x; }; f",
        ] {
            assert_opaque(command);
        }
    }

    #[test]
    fn comment_is_opaque() {
        assert_opaque("ls # list files");
        assert_opaque("ls;#x\nrm y");
        // `#` inside a word is an ordinary character.
        assert_eq!(plain("ls foo#bar"), vec!["ls foo#bar"]);
    }

    #[test]
    fn carriage_return_is_opaque() {
        assert_opaque("ls\r\nrm x");
    }

    #[test]
    fn unterminated_quote_is_invalid() {
        for command in ["ls 'abc", r#"ls "abc"#, "ls abc\\"] {
            let facts = analyze_shell_command(command);
            assert_eq!(facts.parse_state, ShellParseState::Invalid, "{command}");
            assert_opaque(command);
        }
    }

    #[test]
    fn glob_is_recorded_per_command() {
        let facts = analyze_shell_command("ls *.rs | wc -l");
        assert!(facts.commands[0].has_glob);
        assert!(!facts.commands[1].has_glob);
    }

    /// The arguments `sh` itself produces for `set -- <tail>`.
    #[cfg(unix)]
    fn shell_words(dir: &std::path::Path, tail: &str) -> Vec<String> {
        let script =
            format!("set -- {tail}\nfor word in \"$@\"; do printf '%s\\0' \"$word\"; done");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run sh");
        String::from_utf8_lossy(&output.stdout)
            .split_terminator('\0')
            .map(str::to_string)
            .collect()
    }

    /// Every `p` invocation `sh` makes for `line`, as argument lists. `p` is
    /// a function that records its arguments and returns `status`.
    #[cfg(unix)]
    fn shell_invocations(
        dir: &std::path::Path,
        line: &str,
        status: u8,
    ) -> std::collections::BTreeSet<Vec<String>> {
        // One file per call: the two sides of a pipe run at once, and
        // appending to a shared log lets their records interleave.
        let script = format!(
            "S=$(printf '\\002')\n\
             p() {{ r=; for w in \"$@\"; do r=\"$r$w$S\"; done; \
             f=$(mktemp \"$CALLS/XXXXXX\") && printf '%s' \"$r\" > \"$f\"; return {status}; }}\n{line}"
        );
        let calls = dir.join("calls");
        std::fs::create_dir(&calls).expect("create calls dir");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("CALLS", &calls)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run sh");
        assert!(
            output.stderr.is_empty(),
            "sh complained about a line the lexer called plain: {line:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let invocations = std::fs::read_dir(&calls)
            .expect("read calls dir")
            .map(|entry| {
                let record = std::fs::read_to_string(entry.expect("entry").path()).expect("call");
                record
                    .split_terminator('\u{2}')
                    .map(str::to_string)
                    .collect()
            })
            .collect();
        std::fs::remove_dir_all(&calls).expect("remove calls dir");
        invocations
    }

    /// The second claim: when the lexer splits a line into plain commands,
    /// those are the commands the shell runs, no more and no fewer. Each
    /// line is run twice, with every command succeeding and with every
    /// command failing, so that both sides of `&&` and `||` execute. The
    /// lines are the separators and the characters that bend them (quotes,
    /// escapes, comments, expansion and brace characters, line breaks).
    #[cfg(unix)]
    #[test]
    fn plain_command_lists_agree_with_the_shell() {
        use std::collections::BTreeSet;

        let dir = tempfile::tempdir().expect("tempdir");
        for line in [
            "p a ; p b",
            "p a;p b",
            "p a && p b",
            "p a&&p b",
            "p a || p b",
            "p a | p b",
            "p a\np b",
            "p a \n\n p b",
            "p a |\np b",
            "p a &&\np b",
            "p a ;\np b",
            "p a \\\n b",
            "p a ; p b && p c || p d",
            "p a | p b | p c",
            "p a && p b ; p c",
            "p 'a;b' ; p c",
            "p \"a && b\" && p c",
            "p a\\;b ; p c",
            "p a'|'b | p c",
            "p a#b ; p c",
            "p a-b, {x} ; p c",
            "p a=b && p c=d",
            "p \"a\\\"b\" ; p c",
            "p \\\" ; p c",
        ] {
            let facts = analyze_shell_command(line);
            assert!(
                !facts.commands.is_empty() && facts.commands.iter().all(|c| c.program == "p"),
                "the lexer should call {line:?} plain: {facts:?}"
            );
            let expected: BTreeSet<Vec<String>> =
                facts.commands.iter().map(|c| c.args.clone()).collect();
            let mut actual = shell_invocations(dir.path(), line, 0);
            actual.extend(shell_invocations(dir.path(), line, 1));
            assert_eq!(actual, expected, "line {line:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn handwritten_plain_words_agree_with_the_shell() {
        let dir = tempfile::tempdir().expect("tempdir");
        for tail in [
            "a b",
            "'a b' c",
            r#""a b" c"#,
            r#"a"b"'c'd"#,
            r"a\ b",
            r#""a\"b""#,
            r#""a\b""#,
            r#""a\\b""#,
            r#"'a"b'"#,
            r#""a'b""#,
            "''",
            r#""""#,
            "a '' b",
            "-de'le'te",
            r"-\delete",
            r#"-d"elet"e"#,
            "a\\\nb",
            "a \\\n b",
            r#""a$""#,
            "a$ b",
            r#""$""#,
            "a#b",
            "{a}",
            "a{b}c",
            "HEAD@{1}",
            "a,b",
            "a=b",
            "!",
            "a!b",
            "a:b",
            "a%b @ +c",
            "a/b^c]d",
            "'a\nb' c",
            "a\tb",
            "\"a\nb\"",
            "1 -- a.b",
        ] {
            let line = format!("set -- {tail}");
            let facts = analyze_shell_command(&line);
            assert_eq!(facts.commands.len(), 1, "{line:?} should be plain");
            assert_eq!(
                shell_words(dir.path(), tail),
                &facts.commands[0].args[1..],
                "line {line:?}"
            );
        }
    }

    // ── split_leading_cd ────────────────────────────────────────────────────

    #[test]
    fn a_leading_cd_and_chain_splits_into_directory_and_rest() {
        assert_eq!(
            split_leading_cd("cd crates/x && git log"),
            Some(("crates/x".to_string(), "git log".to_string()))
        );
        assert_eq!(
            split_leading_cd("cd 'dir with spaces' && ls -la"),
            Some(("dir with spaces".to_string(), "ls -la".to_string()))
        );
        assert_eq!(
            split_leading_cd("cd ~/tools && rg pattern | head"),
            Some(("~/tools".to_string(), "rg pattern | head".to_string()))
        );
        // No blank before the operator: the words still split.
        assert_eq!(
            split_leading_cd("cd x&&ls"),
            Some(("x".to_string(), "ls".to_string()))
        );
    }

    #[test]
    fn a_line_without_a_leading_cd_and_command_stays_whole() {
        for line in [
            "git log",
            "cd",
            "cd ..",
            "cd && ls",
            "cd x &&",
            "cd x; ls",
            "cd x || ls",
            "cd x & ls",
            "echo cd x && ls",
            "cd $dir && ls",
            "cd x* && ls",
            "cd x && $(make)",
            "cd x && ls # build",
            "cd - && git diff",
            "cd -P x && ls",
            "pushd x && ls",
        ] {
            assert_eq!(split_leading_cd(line), None, "{line:?}");
        }
    }
}
