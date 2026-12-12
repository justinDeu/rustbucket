use super::*;

fn words(list: &[&str]) -> Words {
    let files = [("@q.json".to_string(), "{}".to_string())].into();
    Words::new(
        &list.iter().map(|w| w.to_string()).collect::<Vec<_>>(),
        files,
    )
}

#[test]
fn words_take_flags_anywhere_before_a_double_dash() {
    let mut w = words(&["a", "--then", "next", "b", "--stream", "--", "--stream"]);
    assert!(w.flag("--stream"));
    assert_eq!(w.value("--then").unwrap().as_deref(), Some("next"));
    assert_eq!(w.positional("").unwrap(), "a");
    assert_eq!(w.text("").unwrap(), "b --stream");
    let mut w = words(&["--max=5"]);
    assert_eq!(w.number::<u64>("--max").unwrap(), Some(5));
    assert!(words(&["--max"]).value("--max").is_err());
    assert!(words(&["left"]).done().is_err());
}

#[test]
fn a_file_word_reads_as_what_the_caller_sent() {
    assert_eq!(words(&[]).resolve("@q.json").unwrap(), "{}");
    assert!(words(&[]).resolve("@other.json").is_err());
    // An edit's marker diff and an address are text.
    assert_eq!(
        words(&[]).resolve("@@edit_file@@\na").unwrap(),
        "@@edit_file@@\na"
    );
    assert!(is_file_word("@a.json") && !is_file_word("@@x") && !is_file_word("@"));
}

#[test]
fn keys_take_bare_names_and_the_spec_notation() {
    let names = |list: &[&str]| -> Vec<String> {
        keys(&list.iter().map(|w| w.to_string()).collect::<Vec<_>>())
            .unwrap()
            .into_iter()
            .map(|k| {
                format!(
                    "{}{}{}",
                    if k.ctrl { "C-" } else { "" },
                    if k.shift { "S-" } else { "" },
                    k.key
                )
            })
            .collect()
    };
    assert_eq!(
        names(&["down", "<Enter>", "C-c", "S-Tab", "y"]),
        ["down", "enter", "C-c", "S-tab", "y"]
    );
    assert!(keys(&["<Down".to_string()]).is_err());
    assert!(keys(&[]).is_err());
}
