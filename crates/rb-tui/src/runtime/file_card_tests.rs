//! The cards of `edit_file` and `write_file` drawn on a `TestBackend`: the
//! diff before the call runs, and the diff the result carries after.

use super::tests::make_runtime;
use ratatui::backend::TestBackend;
use rb_ipc::{ContentBlock, Role, TranscriptMessage};
use serde_json::json;

/// Three hunks of a multi-edit, as a call's preview carries them.
const THREE_HUNKS: &str = "@@edit_file@@\n\
    src/lib.txt +3 -3\n\
    @ -1,3 +1,3\n \
    1\talpha\n\
    -2\tbeta\n\
    +2\tBETA-ONE\n \
    3\tgamma\n\
    @ -20,3 +20,3\n \
    20\tmu\n\
    -21\tnu\n\
    +21\tNU-TWO\n \
    22\txi\n\
    @ -40,3 +40,3\n \
    40\tpi\n\
    -41\trho\n\
    +41\tRHO-THREE\n \
    42\tsigma";

fn message(role: Role, id: &str, content: Vec<ContentBlock>) -> TranscriptMessage {
    TranscriptMessage {
        id: id.into(),
        role,
        content,
        created_at: 0,
    }
}

fn tool_use(preview: Option<&str>) -> ContentBlock {
    ContentBlock::ToolUse {
        id: "e1".into(),
        name: "edit_file".into(),
        input: json!({ "path": "src/lib.txt" }),
        preview: preview.map(str::to_string),
    }
}

fn tool_result(display: Option<serde_json::Value>) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: "e1".into(),
        output: "applied 3 edits to src/lib.txt (+3 -3 lines)".into(),
        is_error: false,
        tool_name: Some("edit_file".into()),
        input: Some(json!({ "path": "src/lib.txt" })),
        display,
        modified_by: Vec::new(),
        cleared_at: None,
        images: Vec::new(),
    }
}

/// The screen after drawing a transcript of `messages`, one string per row.
async fn screen(messages: Vec<TranscriptMessage>) -> Vec<String> {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    runtime.snapshot.transcript.messages = messages;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 40)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn has(rows: &[String], needle: &str) -> bool {
    rows.iter().any(|row| row.contains(needle))
}

#[tokio::test]
async fn an_edit_card_shows_every_hunk_of_a_multi_edit_before_it_runs() {
    let rows = screen(vec![message(
        Role::Assistant,
        "a1",
        vec![tool_use(Some(THREE_HUNKS))],
    )])
    .await;
    let text = rows.join("\n");

    assert!(has(&rows, "src/lib.txt  +3 -3"), "{text}");
    for hunk in ["@ -1,3 +1,3", "@ -20,3 +20,3", "@ -40,3 +40,3"] {
        assert!(has(&rows, hunk), "missing {hunk}:\n{text}");
    }
    for changed in ["BETA-ONE", "NU-TWO", "RHO-THREE", "beta", "nu", "rho"] {
        assert!(has(&rows, changed), "missing {changed}:\n{text}");
    }
    // Line numbers from each hunk's own range.
    assert!(
        has(&rows, "+ 21 NU-TWO") || has(&rows, "+21 NU-TWO"),
        "{text}"
    );
    assert!(!has(&rows, "@@edit_file@@"), "the marker leaked:\n{text}");
}

#[tokio::test]
async fn the_diff_the_result_carries_replaces_the_preview_made_before_the_run() {
    let display = json!({ "diff": [{
        "path": "src/lib.txt",
        "kind": "modified",
        "hunks": [
            { "old_start": 7, "old_lines": 2, "new_start": 7, "new_lines": 2,
              "lines": [
                { "kind": "context", "text": "kept-above" },
                { "kind": "remove", "text": "gone-line" },
                { "kind": "add", "text": "arrived-line" },
              ] },
            { "old_start": 50, "old_lines": 1, "new_start": 50, "new_lines": 1,
              "lines": [
                { "kind": "remove", "text": "second-gone" },
                { "kind": "add", "text": "second-arrived" },
              ] },
        ],
    }]});
    let rows = screen(vec![
        message(Role::Assistant, "a1", vec![tool_use(Some(THREE_HUNKS))]),
        message(Role::Tool, "t1", vec![tool_result(Some(display))]),
    ])
    .await;
    let text = rows.join("\n");

    assert!(has(&rows, "src/lib.txt  +2 -2"), "{text}");
    assert!(
        has(&rows, "@ -7,2 +7,2") && has(&rows, "@ -50,1 +50,1"),
        "{text}"
    );
    for shown in ["kept-above", "gone-line", "arrived-line", "second-arrived"] {
        assert!(has(&rows, shown), "missing {shown}:\n{text}");
    }
    // The stale preview is gone, and the result's one-line summary stays.
    assert!(!has(&rows, "BETA-ONE"), "the preview still shows:\n{text}");
    assert!(has(&rows, "applied 3 edits to src/lib.txt"), "{text}");
}

/// The tool resolves "src/lib.txt" to an absolute path. The card title names
/// the file as the call did, and the diff header under it does the same
/// instead of repeating the long path.
#[tokio::test]
async fn the_diff_header_names_the_file_as_the_call_did() {
    let display = json!({ "diff": [{
        "path": "/work/a/long/project/src/lib.txt",
        "kind": "modified",
        "hunks": [{ "old_start": 1, "old_lines": 1, "new_start": 1, "new_lines": 1,
                    "lines": [{ "kind": "remove", "text": "old" },
                              { "kind": "add", "text": "new" }] }],
    }]});
    let rows = screen(vec![
        message(Role::Assistant, "a1", vec![tool_use(Some(THREE_HUNKS))]),
        message(Role::Tool, "t1", vec![tool_result(Some(display))]),
    ])
    .await;
    let text = rows.join("\n");
    assert!(has(&rows, "src/lib.txt  +1 -1"), "{text}");
    assert!(
        !has(&rows, "/work/a/long"),
        "the long path is back:\n{text}"
    );
    // Before the run, the preview's own header reads the same.
    let preview = screen(vec![message(
        Role::Assistant,
        "a1",
        vec![tool_use(Some(
            "@@edit_file@@\n/work/a/long/project/src/lib.txt +1 -1\n@ -1,1 +1,1\n-1\told\n+1\tnew\n",
        ))],
    )])
    .await;
    let text = preview.join("\n");
    assert!(has(&preview, "src/lib.txt  +1 -1"), "{text}");
    assert!(!has(&preview, "/work/a/long"), "{text}");
}

#[tokio::test]
async fn a_result_without_a_display_falls_back_to_the_preview() {
    let rows = screen(vec![
        message(Role::Assistant, "a1", vec![tool_use(Some(THREE_HUNKS))]),
        message(Role::Tool, "t1", vec![tool_result(None)]),
    ])
    .await;
    assert!(has(&rows, "RHO-THREE"), "{}", rows.join("\n"));
}

#[tokio::test]
async fn a_write_that_created_a_file_shows_its_first_lines_not_a_diff() {
    let display = json!({ "diff": [{
        "path": "new.txt", "kind": "created",
        "hunks": [{ "old_start": 0, "old_lines": 0, "new_start": 1, "new_lines": 1,
                    "lines": [{ "kind": "add", "text": "created-body" }] }],
    }]});
    let rows = screen(vec![
        message(
            Role::Assistant,
            "a1",
            vec![ContentBlock::ToolUse {
                id: "e1".into(),
                name: "write_file".into(),
                input: json!({ "path": "new.txt", "content": "created-body\n" }),
                preview: None,
            }],
        ),
        message(
            Role::Tool,
            "t1",
            vec![ContentBlock::ToolResult {
                tool_use_id: "e1".into(),
                output: "wrote 13 bytes to new.txt".into(),
                is_error: false,
                tool_name: Some("write_file".into()),
                input: None,
                display: Some(display),
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        ),
    ])
    .await;
    let text = rows.join("\n");
    assert!(has(&rows, "+ created-body"), "{text}");
    assert!(!has(&rows, "new.txt +1 -0"), "no diff header:\n{text}");
}

#[tokio::test]
async fn an_overwrite_shows_its_diff_in_place_of_the_new_content() {
    let preview = "@@edit_file@@\nnotes.txt +1 -1\n@ -1,1 +1,1\n-1\told-line\n+1\tZZZ-from-diff";
    let rows = screen(vec![message(
        Role::Assistant,
        "a1",
        vec![ContentBlock::ToolUse {
            id: "e1".into(),
            name: "write_file".into(),
            input: json!({ "path": "notes.txt", "content": "input-only-body\n" }),
            preview: Some(preview.into()),
        }],
    )])
    .await;
    let text = rows.join("\n");
    assert!(
        has(&rows, "ZZZ-from-diff") && has(&rows, "old-line"),
        "{text}"
    );
    assert!(
        !has(&rows, "input-only-body"),
        "the content shows too:\n{text}"
    );
}
