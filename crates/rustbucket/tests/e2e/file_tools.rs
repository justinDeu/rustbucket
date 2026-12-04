//! The file tools through the whole stack: the model's call, the permission
//! layer, the tool, the transcript and the next request to the model.

use crate::harness::{Env, Reply, Script};
use rb_schema::transcript::ContentBlock;
use serde_json::{Value, json};

/// The text of the tool message that answers `call_id` in a chat request.
fn tool_message(request: &Value, call_id: &str) -> String {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
        .and_then(|m| m["content"].as_str())
        .unwrap_or_else(|| panic!("no tool message for {call_id} in {request}"))
        .to_string()
}

/// A multi-edit the model spells with `file_path`: the call is judged and
/// recorded under `path`, the file changes once, the model reads a summary
/// without the diff, and the transcript keeps the diff for the UI.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_edit_with_file_path_applies_and_the_result_carries_its_diff() {
    let body: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    let env = Env::new(
        Script::new()
            .tool(
                "r1",
                "read_file",
                json!({ "file_path": "doc.txt", "limit": 3 }),
            )
            .tool(
                "e1",
                "edit_file",
                json!({
                    "file_path": "doc.txt",
                    "edits": [
                        { "old_string": "line 2\n", "new_string": "line two\n" },
                        { "old_string": "line 28\n", "new_string": "line twenty-eight\n" },
                    ],
                }),
            )
            .tool(
                "w1",
                "write_file",
                json!({ "file_path": "fresh.txt", "content": "hello\n" }),
            )
            .text("edited"),
    )
    .await;
    env.write_file("doc.txt", &body);

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "--output-format",
            "json",
            "edit the doc",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();

    let edited = std::fs::read_to_string(env.work_dir.join("doc.txt")).unwrap();
    assert!(edited.contains("line two\n") && edited.contains("line twenty-eight\n"));
    assert_eq!(edited.lines().count(), 30);
    assert_eq!(
        std::fs::read_to_string(env.work_dir.join("fresh.txt")).unwrap(),
        "hello\n"
    );

    // What the model was told.
    let requests = env.server.requests();
    let last = requests.last().expect("a request");
    let read = tool_message(last, "r1");
    assert!(
        read.starts_with("1\tline 1\n2\tline 2\n3\tline 3\n[showing lines 1-3 of 30."),
        "{read}"
    );
    let edit = tool_message(last, "e1");
    assert!(edit.contains("applied 2 edits"), "{edit}");
    assert!(edit.contains("+2 -2 lines"), "{edit}");
    assert!(!edit.contains("@@edit_file@@"), "{edit}");

    // What the transcript kept.
    let record = env.store().peek(&session_id).await.expect("session");
    let blocks: Vec<&ContentBlock> = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .collect();
    let input = blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolUse { id, input, .. } if id == "e1" => Some(input),
            _ => None,
        })
        .expect("the edit call");
    assert_eq!(input["path"], "doc.txt");
    assert!(input.get("file_path").is_none(), "{input}");
    let preview = blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolUse { id, preview, .. } if id == "e1" => preview.clone(),
            _ => None,
        })
        .expect("the edit call carries its diff as a preview");
    assert!(preview.starts_with("@@edit_file@@\n"), "{preview}");
    assert_eq!(preview.matches("\n@ -").count(), 2, "two hunks: {preview}");
    let display = blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                display,
                ..
            } if tool_use_id == "e1" => display.clone(),
            _ => None,
        })
        .expect("the edit result carries a display payload");
    assert_eq!(display["diff"][0]["kind"], "modified");
    assert_eq!(display["diff"][0]["hunks"].as_array().unwrap().len(), 2);
    let created = blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                display,
                ..
            } if tool_use_id == "w1" => display.clone(),
            _ => None,
        })
        .expect("the write result carries a display payload");
    assert_eq!(created["diff"][0]["kind"], "created");
}

/// The multi-edit is one write: an edit that cannot apply refuses the whole
/// call, and the file on disk is the one the model read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_edit_with_one_failing_edit_changes_nothing() {
    let body: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    let env = Env::new(
        Script::new()
            .tool("r1", "read_file", json!({ "path": "doc.txt" }))
            .tool(
                "e1",
                "edit_file",
                json!({
                    "path": "doc.txt",
                    "edits": [
                        { "old_string": "line 2\n", "new_string": "line two\n" },
                        { "old_string": "line 99\n", "new_string": "line ninety-nine\n" },
                    ],
                }),
            )
            .text("could not edit"),
    )
    .await;
    env.write_file("doc.txt", &body);

    let out = env
        .rb(&[
            "run",
            "--permission-mode",
            "allow",
            "--output-format",
            "json",
            "edit the doc",
        ])
        .await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(env.work_dir.join("doc.txt")).unwrap(),
        body,
        "the first edit was not applied on its own"
    );
    let requests = env.server.requests();
    let refusal = tool_message(requests.last().expect("a request"), "e1");
    assert!(
        refusal.contains("edits[1]: old_string not found"),
        "the error names the edit that failed: {refusal}"
    );
    assert!(!refusal.contains("applied 2 edits"), "{refusal}");
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();
    let record = env.store().peek(&session_id).await.expect("session");
    let failed = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|block| {
            matches!(
                block,
                ContentBlock::ToolResult { tool_use_id, is_error: true, display: None, .. }
                    if tool_use_id == "e1"
            )
        });
    assert!(failed, "an error result with no diff for the UI");
}

/// A file that changed after the model read it is not edited or overwritten
/// on what the model remembers of it. The change lands between the read and
/// the edit: the scripted model's reply is where the "other editor" writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_changed_since_it_was_read_is_refused() {
    let doc_path = std::sync::Arc::new(std::sync::Mutex::new(std::path::PathBuf::new()));
    let doc = doc_path.clone();
    let env = Env::new(Script::with(move |index, _| match index {
        0 => Reply::Tools(vec![(
            "r1".into(),
            "read_file".into(),
            json!({ "path": "doc.txt" }),
        )]),
        1 => {
            // Someone else saves the file while the model thinks.
            let path = doc.lock().unwrap().clone();
            std::fs::write(&path, "alpha\nBETA\ngamma\n").expect("the other editor writes");
            Reply::Tools(vec![(
                "e1".into(),
                "edit_file".into(),
                json!({
                    "path": "doc.txt",
                    "old_string": "beta\n",
                    "new_string": "beta two\n",
                }),
            )])
        }
        2 => Reply::Tools(vec![(
            "w1".into(),
            "write_file".into(),
            json!({ "path": "doc.txt", "content": "clobbered\n" }),
        )]),
        _ => Reply::Text("will read it again".into()),
    }))
    .await;
    env.write_file("doc.txt", "alpha\nbeta\ngamma\n");
    *doc_path.lock().unwrap() = env.work_dir.join("doc.txt");

    let out = env
        .rb(&["run", "--permission-mode", "allow", "update the doc"])
        .await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(env.work_dir.join("doc.txt")).unwrap(),
        "alpha\nBETA\ngamma\n",
        "neither call touched the other editor's version"
    );
    let requests = env.server.requests();
    let last = requests.last().expect("a request");
    let edit = tool_message(last, "e1");
    assert!(
        edit.contains("file changed since last read; read it again"),
        "{edit}"
    );
    let write = tool_message(last, "w1");
    assert!(
        write.contains("file changed since last read; read it again"),
        "{write}"
    );
}
