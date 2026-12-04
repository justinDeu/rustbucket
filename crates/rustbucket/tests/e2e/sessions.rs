//! `rustbucket sessions ls` and `rustbucket sessions rm` against a real data
//! directory, through the built binary.

use rb_agent::session::store::SessionStore;
use rb_schema::session::SessionRecord;
use rb_schema::transcript::TranscriptMessage;
use rb_testing::TestDir;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LEGACY_FULL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../rb-agent/tests/fixtures/sessions/legacy-full.json"
));
const LEGACY_FULL_ID: &str = "11111111-2222-4333-8444-555555555555";

struct Env {
    data: TestDir,
    config: TestDir,
}

impl Env {
    fn new() -> Self {
        Self {
            data: TestDir::new(),
            config: TestDir::new(),
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.data.path().join("sessions")
    }

    fn store(&self) -> SessionStore {
        SessionStore::new(self.sessions_dir())
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(None, args)
    }

    /// `run` from the shell directory `cwd`.
    fn run_in(&self, cwd: Option<&Path>, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rustbucket"));
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command
            .args(args)
            .env("RUSTBUCKET_DATA_DIR", self.data.path())
            .env("RUSTBUCKET_CONFIG_DIR", self.config.path())
            .output()
            .expect("run rustbucket")
    }
}

fn session(id: &str, cwd: &str, first: &str, reply: &str, updated_at: u64) -> SessionRecord {
    let mut s = SessionRecord::new("anthropic", "claude-x", cwd);
    s.id = id.to_string();
    s.updated_at = updated_at;
    s.messages.push(TranscriptMessage::user_text(first));
    s.messages.push(TranscriptMessage::assistant_text(reply));
    s
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();
    names
}

async fn seeded() -> Env {
    let env = Env::new();
    let store = env.store();
    store
        .save(&session(
            "aaaa1111",
            "/work/shop",
            "Fix the cart",
            "Fixed it.",
            3000,
        ))
        .await
        .unwrap();
    store
        .save(&session(
            "bbbb2222",
            "/work/blog",
            "Write the intro",
            "Drafted.",
            2000,
        ))
        .await
        .unwrap();
    let mut child = session("cccc3333", "/work/shop", "sub task", "sub done", 2500);
    child.parent_id = Some("aaaa1111".to_string());
    store.save(&child).await.unwrap();
    std::fs::write(
        env.sessions_dir().join(format!("{LEGACY_FULL_ID}.json")),
        LEGACY_FULL,
    )
    .unwrap();
    env
}

#[tokio::test]
async fn ls_json_lists_top_level_sessions_newest_first() {
    let env = seeded().await;
    let out = env.run(&["sessions", "ls", "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    // The old-format session is the newest, the child agent is hidden.
    assert_eq!(ids, vec![LEGACY_FULL_ID, "aaaa1111", "bbbb2222"]);
    assert_eq!(rows[1]["title"], serde_json::Value::Null);
    assert_eq!(rows[1]["first_prompt"], "Fix the cart");
    assert_eq!(rows[1]["preview"], "Fixed it.");
    assert_eq!(rows[1]["message_count"], 2);
    assert_eq!(rows[1]["working_dir"], "/work/shop");
    assert_eq!(
        rows[0]["first_prompt"],
        "Please add a retry to the fetch helper and cover it with a test."
    );
    assert_eq!(rows[0]["message_count"], 4);
}

#[tokio::test]
async fn ls_all_includes_child_sessions_and_dir_narrows() {
    let env = seeded().await;
    let all = env.run(&["sessions", "ls", "--json", "--all"]);
    let rows: serde_json::Value = serde_json::from_slice(&all.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 4);

    let shop = env.run(&["sessions", "ls", "--json", "--dir", "/work/shop"]);
    let rows: serde_json::Value = serde_json::from_slice(&shop.stdout).unwrap();
    let ids: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["aaaa1111"]);
}

#[tokio::test]
async fn ls_hides_sessions_with_no_messages_unless_all() {
    let env = seeded().await;
    // What every launch of the TUI leaves behind.
    let blank = SessionRecord::new("anthropic", "claude-x", "/work/shop");
    env.store().save(&blank).await.unwrap();

    let count = |args: &[&str]| {
        let out = env.run(args);
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        rows.as_array().unwrap().len()
    };
    assert_eq!(count(&["sessions", "ls", "--json"]), 3);
    assert_eq!(count(&["sessions", "ls", "--json", "--all"]), 5);
}

#[tokio::test]
async fn ls_prints_a_table_and_writes_the_index() {
    let env = seeded().await;
    let out = env.run(&["sessions", "ls"]);
    assert!(out.status.success());
    let table = text(&out.stdout);
    let first = table.lines().next().unwrap();
    assert!(first.starts_with("ID"), "{table}");
    assert!(table.contains("Fix the cart"), "{table}");
    assert!(table.contains("/work/blog"), "{table}");
    assert!(
        env.sessions_dir().join(".index.json").exists(),
        "the listing leaves an index behind"
    );
    // The second run reads the index and prints the same table.
    assert_eq!(text(&env.run(&["sessions", "ls"]).stdout), table);
}

#[tokio::test]
async fn ls_with_no_sessions_says_so() {
    let env = Env::new();
    let out = env.run(&["sessions", "ls"]);
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), "No sessions.\n");
    let json = env.run(&["sessions", "ls", "--json"]);
    assert_eq!(text(&json.stdout).trim(), "[]");
}

#[tokio::test]
async fn rm_deletes_by_id_or_prefix_and_leaves_the_rest() {
    let env = seeded().await;
    let out = env.run(&["sessions", "rm", "aaaa"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "deleted aaaa1111 (Fix the cart)\n");
    assert!(!env.store().exists("aaaa1111").await);
    assert!(env.store().exists("bbbb2222").await);
}

#[tokio::test]
async fn the_first_listing_moves_old_sessions_into_their_directories() {
    let env = seeded().await;
    // A session of the layout before the directories, with its output.
    let flat = session("dddd4444", "/work/shop", "An older one", "ok", 100);
    let mut body = String::new();
    rb_agent::session::log::push_header(&mut body, &rb_agent::session::log::log_meta(&flat));
    for message in &flat.messages {
        rb_agent::session::log::push_message(&mut body, flat.updated_at, message);
    }
    let flat_log = env.sessions_dir().join("dddd4444.jsonl");
    std::fs::write(&flat_log, body).unwrap();
    let spill = env.data.path().join("tool_outputs/dddd4444");
    std::fs::create_dir_all(&spill).unwrap();
    std::fs::write(spill.join("call.txt"), "big").unwrap();

    let out = env.run(&["sessions", "ls", "--json", "--all"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 5);

    assert!(!flat_log.exists(), "the flat log moved");
    assert!(!spill.exists(), "the tool output moved");
    let home = env.store().session_dir("dddd4444").expect("in a directory");
    assert!(home.starts_with(env.sessions_dir().join("_work_shop")));
    assert_eq!(
        std::fs::read_to_string(home.join("tool_outputs/call.txt")).unwrap(),
        "big"
    );
    assert!(
        !names(&env.sessions_dir())
            .iter()
            .any(|n| n.ends_with(".json") || n.ends_with(".jsonl"))
    );
}

#[tokio::test]
async fn rm_removes_an_old_format_session_with_the_original_file() {
    let env = seeded().await;
    let out = env.run(&["sessions", "rm", LEGACY_FULL_ID]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.store().exists(LEGACY_FULL_ID).await);
    // Nothing of it is left anywhere under the sessions directory.
    for workspace in names(&env.sessions_dir()) {
        let inside = names(&env.sessions_dir().join(workspace));
        assert!(inside.iter().all(|n| n != LEGACY_FULL_ID), "{inside:?}");
    }
}

#[tokio::test]
async fn rm_takes_the_agents_the_session_spawned_with_it() {
    let env = seeded().await;
    // `seeded` made cccc3333 a child of aaaa1111.
    let spill = env.store().tool_output_dir("cccc3333");
    std::fs::create_dir_all(&spill).unwrap();
    assert!(env.run(&["sessions", "rm", "aaaa1111"]).status.success());
    assert!(!env.store().exists("aaaa1111").await);
    assert!(!env.store().exists("cccc3333").await, "the child went too");
    assert!(!spill.exists());
    assert!(env.store().exists("bbbb2222").await);
}

#[tokio::test]
async fn ls_query_keeps_the_sessions_whose_title_or_first_prompt_has_every_word() {
    let env = seeded().await;
    env.store()
        .rename("bbbb2222", "Blog launch checklist")
        .await
        .unwrap();
    let ids = |args: &[&str]| -> Vec<String> {
        let out = env.run(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        ids(&["sessions", "ls", "--json", "--query", "CART"]),
        vec!["aaaa1111"],
        "a word of the first prompt"
    );
    assert_eq!(
        ids(&["sessions", "ls", "--json", "--query", "checklist blog"]),
        vec!["bbbb2222"],
        "words of a name, in any order"
    );
    assert_eq!(
        ids(&["sessions", "ls", "--json", "--query", "retry fetch"]),
        vec![LEGACY_FULL_ID],
        "an old session's first prompt"
    );
    assert!(ids(&["sessions", "ls", "--json", "--query", "nothing here"]).is_empty());
}

#[tokio::test]
async fn export_prints_markdown_or_json_lines_to_stdout() {
    let env = seeded().await;
    let md = env.run(&["sessions", "export", "aaaa", "-o", "-"]);
    assert!(md.status.success(), "{}", text(&md.stderr));
    let md = text(&md.stdout);
    assert!(md.starts_with("<!-- rustbucket export -->"), "{md}");
    assert!(md.contains("# Fix the cart"), "{md}");
    assert!(md.contains("## Assistant\n\nFixed it."), "{md}");

    let jsonl = env.run(&[
        "sessions", "export", "aaaa1111", "--format", "jsonl", "--output", "-",
    ]);
    assert!(jsonl.status.success(), "{}", text(&jsonl.stderr));
    let lines: Vec<serde_json::Value> = text(&jsonl.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["session"]["id"], "aaaa1111");
    assert_eq!(lines[1]["message"]["content"][0]["text"], "Fix the cart");
}

#[tokio::test]
async fn export_writes_a_file_and_prints_where() {
    let env = seeded().await;
    let target = env.data.path().join("out/cart.jsonl");
    let out = env.run(&[
        "sessions",
        "export",
        "aaaa1111",
        "--format",
        "jsonl",
        "-o",
        target.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), target.to_str().unwrap());
    assert!(
        std::fs::read_to_string(&target)
            .unwrap()
            .contains("Fix the cart")
    );

    // Without a path it goes in the exports folder of the data directory.
    let out = env.run(&["sessions", "export", "bbbb2222"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let written = PathBuf::from(text(&out.stdout).trim());
    assert_eq!(written.parent().unwrap(), env.data.path().join("exports"));
    assert!(written.extension().is_some_and(|e| e == "md"));
}

/// A relative `-o` starts at the shell's directory, not at the session's
/// working directory (`/work/shop` here, which must stay untouched).
#[tokio::test]
async fn a_relative_output_path_starts_at_the_shell_directory() {
    let env = seeded().await;
    let shell = TestDir::new();
    let shell_dir = std::fs::canonicalize(shell.path()).unwrap();
    let out = env.run_in(
        Some(&shell_dir),
        &["sessions", "export", "aaaa1111", "-o", "today.md"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout).trim(),
        shell_dir.join("today.md").to_str().unwrap()
    );
    assert!(
        std::fs::read_to_string(shell_dir.join("today.md"))
            .unwrap()
            .contains("Fix the cart")
    );
    assert!(!Path::new("/work/shop/today.md").exists());
}

#[tokio::test]
async fn export_of_an_unknown_session_fails_and_a_held_one_is_still_read() {
    let env = seeded().await;
    let out = env.run(&["sessions", "export", "zzzz", "-o", "-"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("no session matches"),
        "{}",
        text(&out.stderr)
    );

    // A daemon writing the session holds its lock. An export only reads.
    let holder = env.store();
    holder.load("aaaa1111").await.unwrap();
    let out = env.run(&["sessions", "export", "aaaa1111", "-o", "-"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("Fix the cart"));
    // Removing it is another matter: the lock says someone writes it.
    let out = env.run(&["sessions", "rm", "aaaa1111"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("open in another process"),
        "{}",
        text(&out.stderr)
    );
    assert!(env.store().exists("aaaa1111").await, "nothing was removed");
}

#[tokio::test]
async fn rm_removes_the_spilled_tool_output() {
    let env = seeded().await;
    let spill = env.store().tool_output_dir("aaaa1111");
    std::fs::create_dir_all(&spill).unwrap();
    std::fs::write(spill.join("out.txt"), "x").unwrap();
    assert!(env.run(&["sessions", "rm", "aaaa1111"]).status.success());
    assert!(!spill.exists());
}

#[tokio::test]
async fn rm_reports_unknown_and_ambiguous_ids_and_still_deletes_the_rest() {
    let env = seeded().await;
    env.store()
        .save(&session("aaaa9999", "/work/shop", "Another", "ok", 10))
        .await
        .unwrap();

    let out = env.run(&["sessions", "rm", "zzzz", "aaaa", "bbbb2222"]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(err.contains("zzzz: no session matches"), "{err}");
    assert!(err.contains("aaaa: \"aaaa\" matches 2 sessions"), "{err}");
    assert!(!env.store().exists("bbbb2222").await, "the valid id went");
    assert!(
        env.store().exists("aaaa1111").await,
        "the ambiguous one stayed"
    );
    assert!(env.store().exists("aaaa9999").await);
}

#[tokio::test]
async fn rm_works_when_a_dead_daemon_left_its_socket_behind() {
    let env = seeded().await;
    // A plain file where the socket would be: connecting fails.
    std::fs::write(env.data.path().join("rustbucket.sock"), "").unwrap();
    let out = env.run(&["sessions", "rm", "bbbb2222"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.store().exists("bbbb2222").await);
}

#[tokio::test]
async fn rm_needs_an_id() {
    let env = Env::new();
    assert!(!env.run(&["sessions", "rm"]).status.success());
}
