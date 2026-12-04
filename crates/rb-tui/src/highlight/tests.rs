use super::*;

fn groups(lines: &[Vec<Token>]) -> Vec<Vec<(String, Option<&'static str>)>> {
    lines
        .iter()
        .map(|l| l.iter().map(|t| (t.text.clone(), t.group)).collect())
        .collect()
}

fn find(lines: &[Vec<Token>], text: &str) -> Option<&'static str> {
    lines
        .iter()
        .flatten()
        .find(|t| t.text.trim() == text)
        .and_then(|t| t.group)
}

#[test]
fn rust_keywords_strings_comments_and_numbers_get_groups() {
    let lines = highlight(
        "rust",
        "fn main() {\n    // note\n    let s = \"hi\"; let n = 42;\n}",
    )
    .expect("rust is known");
    assert_eq!(find(&lines, "fn"), Some("keyword"));
    assert_eq!(find(&lines, "// note"), Some("comment"));
    assert_eq!(find(&lines, "42"), Some("number"));
    assert!(
        lines[2]
            .iter()
            .any(|t| t.group == Some("string") && t.text.contains("hi")),
        "{:?}",
        groups(&lines)
    );
}

#[test]
fn tokens_cover_the_line_exactly() {
    let code = "let x = vec![1, 2, 3]; // tail";
    let lines = highlight("rust", code).unwrap();
    let rebuilt: String = lines[0].iter().map(|t| t.text.as_str()).collect();
    assert_eq!(rebuilt, code);
}

#[test]
fn unknown_and_plain_languages_return_none() {
    assert!(highlight("unknownlang", "x").is_none());
    assert!(highlight("text", "x").is_none());
    assert!(highlight("", "x").is_none());
}

#[test]
fn aliases_and_case_resolve() {
    for lang in [
        "RUST", "rs", "py", "python", "js", "ts", "tsx", "sh", "shell", "yml", "json", "toml",
        "diff", "c++", "go",
    ] {
        assert!(canonical(lang).is_some(), "{lang} should resolve");
    }
}

#[test]
fn multi_line_constructs_keep_state_between_lines() {
    let lines = highlight("rust", "/* one\ntwo */ let x = 1;").unwrap();
    assert_eq!(lines[0][0].group, Some("comment"));
    assert_eq!(lines[1][0].group, Some("comment"));
    assert!(lines[1].iter().any(|t| t.group == Some("keyword")));
}

#[test]
fn diff_lines_map_to_diff_groups() {
    let lines = highlight("diff", "@@ -1 +1 @@\n-old\n+new\n ctx").unwrap();
    assert_eq!(lines[1][0].group, Some("diff.del"), "{:?}", groups(&lines));
    assert_eq!(lines[2][0].group, Some("diff.ins"), "{:?}", groups(&lines));
}

#[test]
fn growing_a_block_line_by_line_matches_highlighting_it_whole() {
    let code = "fn main() {\n    let s = \"a\\nb\";\n    /* open\n    still */\n    call(1);\n}";
    let whole = highlight("rust", code).unwrap();
    for end in 1..=code.len() {
        if !code.is_char_boundary(end) {
            continue;
        }
        let partial = highlight("rust", &code[..end]).unwrap();
        let again = {
            // A fresh highlight of the same prefix must agree with the resumed one.
            RESUME.with(|r| *r.borrow_mut() = None);
            highlight("rust", &code[..end]).unwrap()
        };
        assert_eq!(partial, again, "prefix of {end} bytes");
    }
    let last = highlight("rust", code).unwrap();
    assert_eq!(last, whole);
}

#[test]
fn asking_for_the_new_lines_only_returns_the_tail_of_the_whole() {
    let code = "fn main() {\n    let s = \"a\\nb\";\n    /* open\n    still */\n    call(1);\n}";
    for end in 1..=code.len() {
        if !code.is_char_boundary(end) {
            continue;
        }
        RESUME.with(|r| *r.borrow_mut() = None);
        let whole = highlight("rust", &code[..end]).unwrap();
        for from in 0..=whole.len() {
            // Warm the resume slot the way a growing block does, then ask.
            let part = highlight_from("rust", &code[..end], from).unwrap();
            let want = &whole[from.min(whole.len() - 1)..];
            assert_eq!(part, want, "prefix of {end} bytes from line {from}");
        }
    }
    let long = vec!["x"; MAX_LINES + 5].join("\n");
    assert_eq!(highlight_from("rust", &long, MAX_LINES).unwrap().len(), 5);
}

#[test]
fn switching_language_does_not_reuse_state() {
    highlight("rust", "/* open\nstill").unwrap();
    let py = highlight("python", "x = 1\ny = 2").unwrap();
    assert!(py.iter().flatten().all(|t| t.group != Some("comment")));
}

#[test]
fn language_for_path_uses_extensions() {
    assert_eq!(language_for_path("src/main.rs").as_deref(), Some("Rust"));
    assert!(language_for_path("a/b/app.py").is_some());
    assert!(language_for_path("Cargo.toml").is_some());
    assert!(language_for_path("notes.unknownext").is_none());
}

#[test]
fn oversized_input_falls_back_to_plain_lines() {
    let code = vec!["x"; MAX_LINES + 5].join("\n");
    let lines = highlight("rust", &code).unwrap();
    assert_eq!(lines.len(), MAX_LINES + 5);
    assert!(lines.iter().flatten().all(|t| t.group.is_none()));
    let long = format!("let s = \"{}\";", "a".repeat(MAX_LINE_BYTES));
    let lines = highlight("rust", &long).unwrap();
    assert_eq!(lines[0].len(), 1);
}

#[test]
fn separate_lines_highlight_as_one_stream() {
    let lines = highlight_lines("rust", &["let a = 1;", "let b = \"x\";"]).unwrap();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].iter().any(|t| t.group == Some("string")));
}
