//! Typing `@`: the completion under the input, where the mention starts and
//! ends, what it offers (the files of the working directory, the entries of a
//! path, resources, a script's entries), what Tab, Enter and Esc do with it,
//! and what the sent message carries.

use super::tests::{make_runtime, nothing_sent};
use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// The input holds `text`, cursor at its end, in insert mode.
fn type_line(runtime: &mut TuiRuntime, text: &str) {
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = text.to_string();
    runtime.surface.input.cursor = text.len();
}

async fn type_chars(runtime: &mut TuiRuntime, text: &str) {
    for c in text.chars() {
        runtime.handle_key(key(KeyCode::Char(c))).await.unwrap();
    }
}

fn values(runtime: &TuiRuntime) -> Vec<String> {
    runtime.compute_autocomplete_matches()
}

/// A project: sources, docs, a picture, a file the `.gitignore` names.
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, body) in [
        ("src/main.rs", "fn main() {}\n"),
        ("src/runtime/loop.rs", "loop\n"),
        ("docs/guide.md", "# guide\n"),
        ("README.md", "readme\n"),
        ("secret.txt", "hidden by git\n"),
        (".gitignore", "secret.txt\n"),
    ] {
        let full = dir.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, body).unwrap();
    }
    dir
}

/// A runtime working in `dir`, with the file index built: asking for the
/// popup starts the scan, and the test waits for it to land.
async fn runtime_in(
    dir: &std::path::Path,
) -> (
    tempfile::TempDir,
    TuiRuntime,
    tokio::sync::oneshot::Receiver<ClientRequest>,
) {
    let (state, mut runtime, rx) = make_runtime().await;
    runtime.snapshot.working_dir = Some(dir.to_string_lossy().into_owned());
    let wake = runtime.mention.wake();
    type_line(&mut runtime, "@");
    let _ = runtime.compute_autocomplete_items();
    // The scan tells the loop when it ends; the permit it leaves holds even
    // when it ended before this wait began.
    wake.notified().await;
    type_line(&mut runtime, "");
    (state, runtime, rx)
}

#[tokio::test]
async fn at_starts_a_mention_at_the_start_of_the_input_and_after_whitespace() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    for (text, query) in [
        ("@", ""),
        ("@src", "src"),
        ("look at @ma", "ma"),
        ("first line\n@ma", "ma"),
        ("tab\t@ma", "ma"),
    ] {
        type_line(&mut runtime, text);
        match runtime.autocomplete_context() {
            Some(AcContext::Mention { query: got, at }) => {
                assert_eq!(got, query, "{text:?}");
                assert_eq!(&text[at..at + 1], "@", "{text:?}");
            }
            _ => panic!("{text:?} is a mention"),
        }
    }
}

#[tokio::test]
async fn at_inside_a_word_triggers_nothing() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    for text in [
        "me@example.com",
        "mail me@",
        "foo@bar",
        "(@src",
        "a@b @",
        "@src ",
        "@src and more",
    ] {
        type_line(&mut runtime, text);
        // The last four have a closed mention or none under the cursor,
        // except "a@b @" whose cursor is in a mention of its own.
        let in_mention = text == "a@b @";
        assert_eq!(
            matches!(
                runtime.autocomplete_context(),
                Some(AcContext::Mention { .. })
            ),
            in_mention,
            "{text:?}"
        );
        if !in_mention {
            assert!(runtime.compute_autocomplete_items().is_empty(), "{text:?}");
        }
    }
}

#[tokio::test]
async fn typing_at_keeps_the_keyboard_in_the_input_and_opens_no_picker() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "see ");
    type_chars(&mut runtime, "@").await;
    assert!(runtime.lua_ui.overlays.is_empty(), "no picker opened");
    assert!(!runtime.lua_overlay_open());
    assert!(!runtime.window_has_keys(), "no window took the keys");
    assert_eq!(runtime.surface.input.text, "see @");
    assert_eq!(runtime.surface.mode, "insert");
    assert!(!runtime.compute_autocomplete_items().is_empty());

    // The user keeps typing, and the popup follows.
    type_chars(&mut runtime, "mai").await;
    assert_eq!(runtime.surface.input.text, "see @mai");
    assert!(runtime.lua_ui.overlays.is_empty());
    assert_eq!(values(&runtime), ["src/main.rs"]);
}

#[tokio::test]
async fn a_bare_at_lists_the_working_directory() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "@");
    let items = runtime.compute_autocomplete_items();
    assert_eq!(
        items.iter().map(|i| i.value.as_str()).collect::<Vec<_>>(),
        ["docs/", "src/", "README.md"],
        "directories lead; a hidden or ignored name stays out"
    );
    assert_eq!(
        items.iter().map(|i| i.kind).collect::<Vec<_>>(),
        ["dir", "dir", "file"]
    );
}

#[tokio::test]
async fn a_name_matches_the_files_of_the_project_fuzzily() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "read @rd");
    assert_eq!(values(&runtime), ["README.md"]);
    type_line(&mut runtime, "@lp");
    assert_eq!(values(&runtime), ["src/runtime/loop.rs"]);
    type_line(&mut runtime, "@GUIDE");
    assert_eq!(values(&runtime), ["docs/guide.md"]);
    // An ignored file is not in the index, and a name no file has is no popup.
    type_line(&mut runtime, "@secret");
    assert!(runtime.compute_autocomplete_items().is_empty());
    type_line(&mut runtime, "@zzzz");
    assert!(runtime.compute_autocomplete_items().is_empty());
    let item = {
        type_line(&mut runtime, "@main");
        runtime.compute_autocomplete_items().remove(0)
    };
    assert_eq!((item.kind, item.source.as_str()), ("file", "file"));
}

#[tokio::test]
async fn the_scan_runs_off_the_loop_and_wakes_it() {
    let work = project();
    let (_state, mut runtime, _rx) = make_runtime().await;
    runtime.snapshot.working_dir = Some(work.path().to_string_lossy().into_owned());
    let wake = runtime.mention.wake();
    type_line(&mut runtime, "@main");
    // The popup answers at once, whether or not the scan has ended, and the
    // scan tells the loop when it is done, and the files are there.
    let _ = runtime.compute_autocomplete_items();
    wake.notified().await;
    assert_eq!(values(&runtime), ["src/main.rs"]);
}

#[tokio::test]
async fn an_absolute_path_completes_and_steps_into_directories() {
    let work = project();
    let elsewhere = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    let base = elsewhere.path().display().to_string();
    type_line(&mut runtime, &format!("open @{base}/"));
    assert_eq!(
        values(&runtime),
        [
            format!("{base}/docs/"),
            format!("{base}/src/"),
            format!("{base}/README.md"),
            format!("{base}/secret.txt"),
        ],
        "a path outside the working directory lists what is there, ignored files too"
    );

    // Tab on a directory keeps the completion open for the next name.
    type_line(&mut runtime, &format!("open @{base}/sr"));
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, format!("open @{base}/src/"));
    assert_eq!(
        runtime.surface.input.cursor,
        runtime.surface.input.text.len()
    );
    assert_eq!(
        values(&runtime),
        [
            format!("{base}/src/runtime/"),
            format!("{base}/src/main.rs")
        ]
    );
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(
        runtime.surface.input.text,
        format!("open @{base}/src/runtime/")
    );
    type_chars(&mut runtime, "lo").await;
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(
        runtime.surface.input.text,
        format!("open @{base}/src/runtime/loop.rs "),
        "a file ends the mention with a space"
    );
    assert!(runtime.compute_autocomplete_items().is_empty());
}

#[tokio::test]
async fn a_lone_slash_lists_the_root_and_a_missing_path_lists_nothing() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "@/");
    assert!(
        !values(&runtime).is_empty(),
        "`@/` completes the entries of the root"
    );
    assert!(values(&runtime).iter().all(|value| value.starts_with('/')));
    type_line(&mut runtime, "@/no/such/dir/");
    assert!(values(&runtime).is_empty());
}

#[tokio::test]
async fn a_home_path_completes_under_the_home_directory() {
    let work = project();
    let home = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    runtime.mention.set_home(Some(home.path().to_path_buf()));
    type_line(&mut runtime, "@~");
    assert_eq!(values(&runtime), ["~/"]);
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@~/");
    assert_eq!(
        values(&runtime),
        ["~/docs/", "~/src/", "~/README.md", "~/secret.txt"]
    );
    type_chars(&mut runtime, "do").await;
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@~/docs/");
    assert_eq!(values(&runtime), ["~/docs/guide.md"]);
}

#[tokio::test]
async fn relative_paths_start_at_the_working_directory() {
    let work = project();
    let inside = work.path().join("src");
    let (_state, mut runtime, _rx) = runtime_in(&inside).await;
    type_line(&mut runtime, "@./");
    assert_eq!(values(&runtime), ["./runtime/", "./main.rs"]);
    type_line(&mut runtime, "@./ru");
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@./runtime/");
    assert_eq!(values(&runtime), ["./runtime/loop.rs"]);

    type_line(&mut runtime, "@../");
    assert_eq!(
        values(&runtime),
        ["../docs/", "../src/", "../README.md", "../secret.txt"]
    );
    type_line(&mut runtime, "@../do");
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@../docs/");
    // A name with a slash steps through the tree from the working directory.
    type_line(&mut runtime, "@runtime/");
    assert_eq!(values(&runtime), ["runtime/loop.rs"]);
}

#[tokio::test]
async fn tab_completes_a_file_in_the_middle_of_a_line() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    // Cursor right after `@gu`, with more words behind it.
    type_line(&mut runtime, "explain @gu please");
    runtime.surface.input.cursor = "explain @gu".len();
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "explain @docs/guide.md please");
    assert_eq!(
        runtime.surface.input.cursor,
        "explain @docs/guide.md ".len(),
        "the cursor is past the space that was already there"
    );

    // A cursor inside the word replaces the whole word.
    type_line(&mut runtime, "see @ma.rs");
    runtime.surface.input.cursor = "see @ma".len();
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "see @src/main.rs ");
}

#[tokio::test]
async fn esc_closes_the_popup_and_a_space_ends_the_mention() {
    let work = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "look @ma");
    assert!(!values(&runtime).is_empty());

    runtime.handle_key(key(KeyCode::Esc)).await.unwrap();
    assert!(values(&runtime).is_empty());
    assert_eq!(runtime.surface.input.text, "look @ma", "the text is kept");
    assert_eq!(runtime.surface.mode, "insert");

    // Typing carries on as normal, and the popup is back for the new text.
    type_chars(&mut runtime, "i").await;
    assert_eq!(runtime.surface.input.text, "look @mai");
    assert_eq!(values(&runtime), ["src/main.rs"]);

    // A space leaves the mention as typed.
    type_chars(&mut runtime, " ").await;
    assert_eq!(runtime.surface.input.text, "look @mai ");
    assert!(values(&runtime).is_empty());
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn enter_completes_a_partial_name_and_sends_a_name_typed_whole() {
    let work = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "read @main");
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        runtime.surface.input.text, "read @src/main.rs ",
        "Enter on a partial name completes it and sends nothing"
    );

    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    match rx.await.unwrap() {
        ClientRequest::SubmitInput {
            content, mentions, ..
        } => {
            assert_eq!(content, "read @src/main.rs");
            assert_eq!(mentions.len(), 1);
            assert_eq!(mentions[0].path, "src/main.rs");
            assert_eq!(mentions[0].content, "fn main() {}\n");
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_on_a_file_whose_name_is_typed_in_full_sends_the_line() {
    let work = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "read @src/main.rs");
    assert_eq!(values(&runtime), ["src/main.rs"]);
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    match rx.await.unwrap() {
        ClientRequest::SubmitInput {
            content, mentions, ..
        } => {
            assert_eq!(content, "read @src/main.rs");
            assert_eq!(mentions[0].path, "src/main.rs");
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_after_a_lone_at_sends_the_line_and_picks_no_file() {
    let work = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "look at @");
    assert!(!values(&runtime).is_empty(), "the popup lists the files");
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    match rx.await.unwrap() {
        ClientRequest::SubmitInput { content, .. } => assert_eq!(content, "look at @"),
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn enter_on_a_directory_steps_into_it() {
    let work = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "@src/");
    // The highlight is on `src/runtime/`: a directory completes, never sends.
    runtime.handle_key(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@src/runtime/");
    assert!(nothing_sent(rx).await);
}

#[tokio::test]
async fn the_arrow_keys_move_the_highlight_and_tab_takes_it() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "@");
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Down)).await.unwrap();
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@README.md ");
}

#[tokio::test]
async fn hand_typed_mentions_of_every_path_kind_still_resolve_when_sent() {
    let work = project();
    let other = project();
    let (_state, mut runtime, rx) = runtime_in(work.path()).await;
    let absolute = other.path().join("README.md");
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = format!(
        "@./src/main.rs @src/runtime/loop.rs @{} and @missing.rs, @docs/.",
        absolute.display()
    );
    runtime.surface.input.cursor = 0;
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    match rx.await.unwrap() {
        ClientRequest::SubmitInput { mentions, .. } => {
            let paths: Vec<_> = mentions.iter().map(|m| m.path.clone()).collect();
            assert_eq!(
                paths,
                [
                    "./src/main.rs".to_string(),
                    "src/runtime/loop.rs".to_string(),
                    absolute.display().to_string(),
                ],
                "a name with no file is not carried"
            );
            assert_eq!(mentions[2].content, "readme\n");
        }
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn mcp_resources_and_script_entries_join_the_files() {
    let work = project();
    let (state, mut runtime, _rx) = runtime_in(work.path()).await;
    runtime.snapshot.mcp.resources = vec![rb_schema::ipc::McpResourceInfo {
        server: "github".into(),
        uri: "repo://docs".into(),
        name: "docs".into(),
        description: Some("The docs".into()),
        mime_type: None,
    }];
    let config = state.path().join("mention.lua");
    std::fs::write(
        &config,
        r#"
        rb.ui.mention.register("agents", function(query, ctx)
          return {
            { label = "@parser", insert = "parser ", detail = "agent · sonnet" },
            { label = "@docs/guide.md", insert = "docs/guide.md", detail = "shadowed by the file" },
          }
        end)
        rb.ui.mention.register("broken", function() error("no entries today") end)
        "#,
    )
    .unwrap();
    runtime.lua.run_test_file(&config).unwrap();

    type_line(&mut runtime, "@");
    let items = runtime.compute_autocomplete_items();
    let agent = items.iter().find(|i| i.kind == "agent").expect("the agent");
    assert_eq!(agent.value, "@parser");
    assert_eq!(agent.description, "agent · sonnet");
    assert_eq!(agent.insert.as_deref(), Some("parser "));
    assert_eq!(agent.source, "agents");
    assert_eq!(items[0].value, "@parser", "scripts lead the list");
    assert!(items.iter().any(|i| i.value == "@docs/guide.md"));

    // Choosing it puts the insert after the `@`: `@parser `.
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@parser ");
    assert!(runtime.compute_autocomplete_items().is_empty());

    // Typing narrows by the label and by the insert, and a path asks no source.
    type_line(&mut runtime, "@pars");
    assert_eq!(values(&runtime), ["@parser"]);
    type_line(&mut runtime, "@docs/");
    assert!(
        runtime
            .compute_autocomplete_items()
            .iter()
            .all(|i| i.kind != "agent")
    );

    // A name a file has is the file's.
    type_line(&mut runtime, "@guide");
    assert_eq!(values(&runtime), ["docs/guide.md"]);

    // A resource matches by `server:uri`.
    type_line(&mut runtime, "@github");
    let items = runtime.compute_autocomplete_items();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].value, "github:repo://docs");
    assert_eq!(
        (items[0].kind, items[0].description.as_str()),
        ("mcp", "The docs")
    );
    runtime.handle_key(key(KeyCode::Tab)).await.unwrap();
    assert_eq!(runtime.surface.input.text, "@github:repo://docs ");
}

#[tokio::test]
async fn a_slash_command_line_keeps_its_own_completion() {
    let work = project();
    let (_state, mut runtime, _rx) = runtime_in(work.path()).await;
    type_line(&mut runtime, "/mo");
    assert!(matches!(
        runtime.autocomplete_context(),
        Some(AcContext::Command { .. })
    ));
    type_line(&mut runtime, "/model @src");
    assert!(!matches!(
        runtime.autocomplete_context(),
        Some(AcContext::Mention { .. })
    ));
}
