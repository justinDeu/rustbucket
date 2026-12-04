//! `rb.session` and `rb.inject` seen from Lua, against a session host that
//! keeps its sessions in memory: the owner of every call, the session of
//! every callback, the refusals and the shapes (`lua-api.md` 4 and 11).

use super::api::host::ReadFile;
use super::{LuaHost, SessionHost};
use futures_util::future::BoxFuture;
use mlua::MultiValue;
use rb_agent::session::entries::LiveSession;
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_schema::hook::*;
use rb_schema::session::PluginEntry;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Fake {
    sessions: Mutex<HashMap<String, LiveSession>>,
    parents: Mutex<HashMap<String, String>>,
    titles: Mutex<Vec<(String, String, String)>>,
    rewinds: Mutex<Vec<(String, usize)>>,
    queued: Mutex<Vec<(String, String, NoteSpec, bool)>>,
    files: Mutex<Vec<ReadFile>>,
    rewind_error: Mutex<Option<String>>,
    emitted: Mutex<Vec<(String, String, String, Value)>>,
    emit_error: Mutex<Option<String>>,
}

impl Fake {
    /// What `rb.emit` sent: session, plugin, name and payload, in order.
    pub(super) fn emitted(&self) -> Vec<(String, String, String, Value)> {
        self.emitted.lock().unwrap().clone()
    }

    /// The rewinds `rb.session.rewind` asked for, as session and message
    /// count.
    pub(super) fn rewinds_made(&self) -> Vec<(String, usize)> {
        self.rewinds.lock().unwrap().clone()
    }

    /// Make `rb.emit` fail with `error`, as a cap would.
    pub(super) fn refuse_emits(&self, error: &str) {
        *self.emit_error.lock().unwrap() = Some(error.to_string());
    }

    fn with<R>(&self, session: &str, f: impl FnOnce(&mut LiveSession) -> R) -> R {
        let mut sessions = self.sessions.lock().unwrap();
        f(sessions
            .entry(session.to_string())
            .or_insert_with(|| LiveSession::unlogged(Vec::new(), 0, None)))
    }

    /// The transcript of `session` now holds `messages` messages.
    pub(super) fn at(&self, session: &str, messages: usize) {
        self.with(session, |live| live.saw(messages, None));
    }

    fn child(&self, child: &str, parent: &str) {
        self.parents
            .lock()
            .unwrap()
            .insert(child.to_string(), parent.to_string());
    }
}

impl SessionHost for Fake {
    fn root_session(&self, session: &str) -> String {
        let parents = self.parents.lock().unwrap();
        let mut current = session.to_string();
        while let Some(parent) = parents.get(&current) {
            current = parent.clone();
        }
        current
    }

    fn entries(&self, session: &str) -> Vec<PluginEntry> {
        self.with(session, |live| live.entries().to_vec())
    }

    fn append(&self, session: &str, owner: &str, kind: &str, data: Value) -> Result<(), String> {
        self.with(session, |live| live.append(owner, kind, data))
            .map_err(|e| e.to_string())
    }

    fn state_get(&self, session: &str, owner: &str, key: &str) -> Option<Value> {
        self.with(session, |live| live.state(owner, key).cloned())
    }

    fn state_set(&self, session: &str, owner: &str, key: &str, value: Value) -> Result<(), String> {
        self.with(session, |live| live.set_state(owner, key, value))
            .map_err(|e| e.to_string())
    }

    fn read_files(&self, _session: &str) -> BoxFuture<'static, Result<Vec<ReadFile>, String>> {
        let files = self.files.lock().unwrap().clone();
        Box::pin(async move { Ok(files) })
    }

    fn set_title(
        &self,
        session: &str,
        owner: &str,
        text: &str,
    ) -> BoxFuture<'static, Result<bool, String>> {
        self.titles
            .lock()
            .unwrap()
            .push((session.into(), owner.into(), text.into()));
        Box::pin(async { Ok(true) })
    }

    fn rewind(&self, session: &str, keep: usize) -> BoxFuture<'static, Result<(), String>> {
        self.rewinds.lock().unwrap().push((session.into(), keep));
        let error = self.rewind_error.lock().unwrap().clone();
        Box::pin(async move { error.map_or(Ok(()), Err) })
    }

    fn queue_note(
        &self,
        session: &str,
        source: &str,
        note: NoteSpec,
        wake: bool,
    ) -> Result<(), String> {
        self.queued
            .lock()
            .unwrap()
            .push((session.into(), source.into(), note, wake));
        Ok(())
    }

    fn emit(&self, session: &str, plugin: &str, name: &str, payload: Value) -> Result<(), String> {
        if let Some(error) = self.emit_error.lock().unwrap().clone() {
            return Err(error);
        }
        self.emitted
            .lock()
            .unwrap()
            .push((session.into(), plugin.into(), name.into(), payload));
        Ok(())
    }

    fn prompt_report(
        &self,
        _session: &str,
        _agent: Option<String>,
    ) -> futures_util::future::BoxFuture<'static, Result<serde_json::Value, String>> {
        Box::pin(async { Err("no prompt here".to_string()) })
    }
}

pub(super) fn host() -> (Arc<LuaHost>, Arc<Fake>) {
    let host = LuaHost::new().expect("host");
    let fake = Arc::new(Fake::default());
    host.bind_session_host(fake.clone());
    (Arc::new(host), fake)
}

/// Load `init` as the files of `owner` do: `user`, `project` or
/// `plugin:<name>`.
pub(super) fn load(host: &LuaHost, owner: &str, init: &str) {
    host.set_hook_owner(owner);
    host.run_user_init(std::path::Path::new("init.lua"), init)
        .expect("init runs");
}

pub(super) fn fire(session: &str, tool: &str) -> ToolRunCtx {
    ToolRunCtx {
        call: ToolCallCtx {
            session_id: session.into(),
            turn_id: "t1".into(),
            tool: tool.into(),
            tool_use_id: format!("{session}-{tool}"),
            input: json!({}),
            cwd: "/work".into(),
            agent: None,
            mode: "regular".into(),
            category: "read".into(),
            resources: vec![],
            command: None,
            mcp: None,
        },
        approved: false,
    }
}

/// Fire `tool.call` for `session` and take what the handlers denied with.
pub(super) async fn say(host: &LuaHost, session: &str, tool: &str) -> String {
    use rb_agent::hooks::Hooks;
    match host.tool_call(&fire(session, tool)).await {
        ToolVerdict::Deny { reason } => reason,
        other => panic!("no handler spoke: {other:?}"),
    }
}

/// Fire `tool.call` for `session` and let the handlers do their work.
pub(super) async fn poke(host: &LuaHost, session: &str, tool: &str) {
    use rb_agent::hooks::Hooks;
    host.tool_call(&fire(session, tool)).await;
}

/// Run `code` as a callback the user started (a command, say) in `session`.
pub(super) async fn as_user_command(
    host: &LuaHost,
    session: &str,
    code: &str,
) -> Result<String, CallError> {
    let actor = host.hooks.actor.clone();
    let spec = Callback {
        label: "test command".to_string(),
        root: Root::new(Owner::User, "test command"),
        session: Some(session.to_string()),
        user_started: true,
        budget: Duration::from_secs(2),
        exceeded: "budget",
    };
    let code = code.to_string();
    actor
        .call(
            spec,
            actor.scopes().callback_token(Some(session), true),
            Duration::from_secs(5),
            move |lua| {
                let function = lua.load(&code).set_name("user:test").into_function()?;
                Ok((function, MultiValue::new()))
            },
            |_, values| rb_lua::actor::first(values).to_string(),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn state_is_kept_per_plugin_and_key_and_session() {
    let (host, fake) = host();
    fake.at("s1", 4);
    load(
        &host,
        "plugin:a",
        r#"rb.on("tool.call", function(ctx)
          if ctx.tool == "set" then rb.session.state.set("k", { n = ctx.session_id }) end
          if ctx.tool == "get" then
            return { deny = tostring(rb.session.state.get("k") and rb.session.state.get("k").n) }
          end
        end)"#,
    );
    load(
        &host,
        "plugin:b",
        r#"rb.on("tool.call", function(ctx)
          if ctx.tool == "set" then rb.session.state.set("k", "from b") end
        end)"#,
    );
    assert_eq!(say(&host, "s1", "get").await, "nil");
    poke(&host, "s1", "set").await;
    assert_eq!(say(&host, "s1", "get").await, "s1");
    assert_eq!(say(&host, "s2", "get").await, "nil", "another session");
    let rows = fake.entries("s1");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].plugin, "plugin:a");
    assert_eq!(rows[0].at_message, 4);
    assert_eq!(rows[1].plugin, "plugin:b");
    assert_eq!(
        fake.state_get("s1", "plugin:b", "k"),
        Some(json!("from b")),
        "plugin a's key is not plugin b's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_for_one_key_within_one_message_leave_the_last() {
    let (host, fake) = host();
    fake.at("s", 2);
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          rb.session.state.set("k", 1)
          rb.session.state.set("k", 2)
          rb.session.state.set("k", 3)
        end)"#,
    );
    poke(&host, "s", "x").await;
    assert_eq!(fake.entries("s").len(), 1);
    assert_eq!(fake.state_get("s", "user", "k"), Some(json!(3)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setting_nil_clears_a_key_and_a_value_reads_back_as_it_went_in() {
    let (host, _fake) = host();
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          rb.session.state.set("list", { 1, 2, { deep = rb.json.null } })
          local list = rb.session.state.get("list")
          local seen = #list .. ":" .. tostring(list[3].deep == rb.json.null)
          rb.session.state.set("list", nil)
          return { deny = seen .. ":" .. tostring(rb.session.state.get("list")) }
        end)"#,
    );
    assert_eq!(say(&host, "s", "x").await, "3:true:nil");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entries_belong_to_the_plugin_and_show_what_was_written() {
    let (host, fake) = host();
    fake.at("s", 3);
    load(
        &host,
        "plugin:a",
        r#"rb.on("tool.call", function(ctx)
          if ctx.tool == "write" then
            rb.session.append("mark", { n = 1 })
            rb.session.append("other", "x")
            rb.session.state.set("hidden", true)
            return nil
          end
          if ctx.tool ~= "read" then return nil end
          local marks = rb.session.entries("mark")
          local all = rb.session.entries()
          return { deny = #marks .. "," .. #all .. "," .. marks[1].kind .. "," .. marks[1].at_message .. "," .. marks[1].data.n }
        end)"#,
    );
    load(
        &host,
        "plugin:b",
        r#"rb.on("tool.call", function(ctx)
          if ctx.tool == "peek" then return { deny = "b sees " .. #rb.session.entries() } end
        end)"#,
    );
    poke(&host, "s", "write").await;
    // The state entry is not an entry a plugin appended.
    assert_eq!(say(&host, "s", "read").await, "1,2,mark,3,1");
    assert_eq!(say(&host, "s", "peek").await, "b sees 0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_true_reaches_the_top_level_session_of_the_tree() {
    let (host, fake) = host();
    fake.child("child", "top");
    fake.at("top", 10);
    fake.at("child", 2);
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          rb.session.state.set("own", ctx.session_id)
          rb.session.state.set("shared", ctx.session_id, { root = true })
          rb.session.append("mark", ctx.session_id, { root = true })
          return { deny = rb.session.state.get("shared", { root = true }) .. "/" .. #rb.session.entries("mark", { root = true }) .. "/" .. #rb.session.entries("mark") }
        end)"#,
    );
    assert_eq!(say(&host, "child", "x").await, "child/1/0");
    assert_eq!(
        fake.state_get("child", "user", "own"),
        Some(json!("child")),
        "the child's own state"
    );
    assert_eq!(fake.state_get("top", "user", "own"), None);
    assert_eq!(
        fake.state_get("top", "user", "shared"),
        Some(json!("child")),
        "written to the root"
    );
    let marks = fake.entries("top");
    assert!(marks.iter().any(|e| e.kind == "mark" && e.at_message == 10));
    assert_eq!(fake.state_get("child", "user", "shared"), None);
}

/// Children share one VM and their hooks interleave at waits. Each callback
/// still reads and writes its own session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_children_writing_state_in_parallel_do_not_cross() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:a",
        r#"rb.on("tool.call", function(ctx)
          local seen = {}
          for i = 1, 6 do
            rb.session.state.set("k", ctx.session_id .. i)
            rb.session.append("step", i)
            rb.async.sleep(5 + (#ctx.session_id * i) % 7)
            table.insert(seen, rb.session.state.get("k"))
          end
          return { deny = table.concat(seen, ",") }
        end)"#,
    );
    let (a, b) = tokio::join!(say(&host, "kid-a", "x"), say(&host, "kid-rb", "x"));
    let expect = |name: &str| {
        (1..=6)
            .map(|i| format!("{name}{i}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    assert_eq!(a, expect("kid-a"));
    assert_eq!(b, expect("kid-rb"));
    for session in ["kid-a", "kid-rb"] {
        let steps = fake
            .entries(session)
            .iter()
            .filter(|e| e.kind == "step")
            .count();
        assert_eq!(steps, 6, "{session}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_calls_check_their_arguments_and_say_what_is_wrong() {
    let (host, fake) = host();
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          local function fails(f, ...)
            local ok, err = pcall(f, ...)
            assert(not ok, "expected an error")
            return tostring(err)
          end
          local out = {}
          out[1] = fails(rb.session.append, "Bad Kind", 1)
          out[2] = fails(rb.session.append, "__state", 1)
          out[3] = fails(rb.session.append, "mark", 1, { root = "yes" })
          out[4] = fails(rb.session.append, "mark", 1, { where = true })
          out[5] = fails(rb.session.append, "mark", { 1, nil, 3 })
          out[6] = fails(rb.session.state.set, "", 1)
          out[7] = fails(rb.session.state.get, string.rep("k", 200))
          out[8] = fails(rb.session.append, "mark", string.rep("x", 300000))
          return { deny = table.concat(out, "\n") }
        end)"#,
    );
    let reason = say(&host, "s", "x").await;
    let lines: Vec<&str> = reason.lines().collect();
    assert_eq!(lines.len(), 8, "{reason}");
    assert!(lines[0].contains("rb.session.append") && lines[0].contains("[a-z0-9_.-]{1,64}"));
    assert!(lines[1].contains("starts with __"), "{}", lines[1]);
    assert!(
        lines[2].contains("option root must be a boolean"),
        "{}",
        lines[2]
    );
    assert!(
        lines[3].contains(r#"unknown option "where""#),
        "{}",
        lines[3]
    );
    assert!(lines[4].contains("data"), "{}", lines[4]);
    assert!(lines[5].contains("rb.session.state.set"), "{}", lines[5]);
    assert!(lines[6].contains("rb.session.state.get"), "{}", lines[6]);
    assert!(lines[7].contains("over the"), "{}", lines[7]);
    assert!(
        fake.entries("s").is_empty(),
        "a refused call writes nothing"
    );
}

#[test]
fn the_calls_are_not_available_while_loading() {
    let (host, _fake) = host();
    for call in [
        r#"rb.session.append("mark", 1)"#,
        r#"rb.session.state.get("k")"#,
        r#"rb.session.entries()"#,
        r#"rb.inject.queue({ key = "k", text = "t" })"#,
        r#"rb.session.id()"#,
    ] {
        host.set_hook_owner("user");
        let error = host
            .run_user_init(std::path::Path::new("init.lua"), call)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("runs in a callback, not while the files load"),
            "{call}: {error}"
        );
    }
    // The waiting ones say so too.
    for call in [
        "rb.session.read_files()",
        r#"rb.session.set_title("t")"#,
        "rb.session.rewind(0)",
    ] {
        let error = host
            .run_user_init(std::path::Path::new("init.lua"), call)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("runs in a callback, not while the files load"),
            "{call}: {error}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_vm_no_engine_bound_refuses_the_calls() {
    let host = Arc::new(LuaHost::new().expect("host"));
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.session.state.set, "k", 1)
          return { deny = tostring(err) }
        end)"#,
    );
    let reason = say(&host, "s", "x").await;
    assert!(
        reason.contains("this VM has no sessions to act on"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_cannot_rewind_the_session() {
    let (host, fake) = host();
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.session.rewind, 2)
          return { deny = (ok and "rewound" or tostring(err)) }
        end)"#,
    );
    let reason = say(&host, "s", "x").await;
    assert!(
        reason.contains("rb.session.rewind: only a command or a request the user started"),
        "{reason}"
    );
    assert!(fake.rewinds.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_the_user_started_can_rewind_and_hears_why_it_cannot() {
    let (host, fake) = host();
    let done = as_user_command(&host, "s", "rb.session.rewind(4) return 'ok'")
        .await
        .unwrap();
    assert_eq!(done, "ok");
    assert_eq!(*fake.rewinds.lock().unwrap(), [("s".to_string(), 4)]);

    *fake.rewind_error.lock().unwrap() = Some("a turn is running".to_string());
    let refused = as_user_command(
        &host,
        "s",
        "local ok, err = pcall(rb.session.rewind, 1) return tostring(err)",
    )
    .await
    .unwrap();
    assert!(
        refused.contains("rb.session.rewind: a turn is running"),
        "{refused}"
    );

    let negative = as_user_command(
        &host,
        "s",
        "local ok, err = pcall(rb.session.rewind, -1) return tostring(err)",
    )
    .await
    .unwrap();
    assert!(negative.contains("negative"), "{negative}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_files_and_set_title_reach_the_host() {
    let (host, fake) = host();
    fake.files.lock().unwrap().push(ReadFile {
        path: "/work/a.rs".into(),
        read_at: 1.5,
        mtime: 1.0,
        mtime_ns: 1_000_000_000,
        sha256: "ab".repeat(32),
        bytes: 12,
    });
    load(
        &host,
        "plugin:titles",
        r#"rb.on("tool.call", function(ctx)
          local files = rb.session.read_files()
          rb.session.set_title("Fix the parser")
          local f = files[1]
          return { deny = #files .. " " .. f.path .. " " .. f.bytes .. " " .. f.mtime_ns .. " " .. #f.sha256 .. " " .. f.read_at }
        end)"#,
    );
    assert_eq!(
        say(&host, "s", "x").await,
        format!("1 /work/a.rs 12 1000000000 64 1.5")
    );
    assert_eq!(
        *fake.titles.lock().unwrap(),
        [("s".into(), "plugin:titles".into(), "Fix the parser".into())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_title_is_refused() {
    let (host, fake) = host();
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          local ok, err = pcall(rb.session.set_title, "   ")
          return { deny = tostring(err) }
        end)"#,
    );
    assert!(say(&host, "s", "x").await.contains("the title is empty"));
    assert!(fake.titles.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_is_queued_for_the_callbacks_session_under_its_owner() {
    let (host, fake) = host();
    load(
        &host,
        "plugin:git",
        r#"rb.on("tool.call", function(ctx)
          rb.inject.queue({
            key = "status", text = "main is clean", kind = "git.status",
            lifetime = "cleared", on_compact = "reinject", priority = 3, untrusted = true,
          })
          return { deny = "queued" }
        end)"#,
    );
    say(&host, "kid", "x").await;
    let queued = fake.queued.lock().unwrap().clone();
    let [(session, source, note, wake)] = &queued[..] else {
        panic!("{queued:?}");
    };
    assert_eq!(
        (session.as_str(), source.as_str(), *wake),
        ("kid", "plugin:git", false)
    );
    assert_eq!(note.key, "status");
    assert_eq!(note.kind.as_deref(), Some("git.status"));
    assert_eq!(note.lifetime, NoteLifetime::Cleared);
    assert_eq!(note.on_compact, OnCompact::Reinject);
    assert_eq!(note.priority, 3);
    assert!(note.untrusted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_that_is_not_well_formed_is_refused_with_its_field() {
    let (host, fake) = host();
    load(
        &host,
        "user",
        r#"rb.on("tool.call", function(ctx)
          local out = {}
          local function bad(note, opts)
            local ok, err = pcall(rb.inject.queue, note, opts)
            assert(not ok, "expected an error")
            out[#out + 1] = tostring(err)
          end
          bad({ text = "no key" })
          bad({ key = "Bad Key", text = "t" })
          bad({ key = "k", text = "   " })
          bad({ key = "k", text = "t", color = "red" })
          bad({ key = "k", text = "t", lifetime = "forever" })
          bad({ key = "k", text = "t", kind = "No Good" })
          bad({ key = "k", text = "t" }, { sleep = true })
          bad({ key = "k", text = "t" }, { wake = "yes" })
          return { deny = table.concat(out, "\n") }
        end)"#,
    );
    let reason = say(&host, "s", "x").await;
    let lines: Vec<&str> = reason.lines().collect();
    assert_eq!(lines.len(), 8, "{reason}");
    assert!(lines[0].contains("key"), "{}", lines[0]);
    assert!(lines[1].contains("note.key"), "{}", lines[1]);
    assert!(lines[2].contains("note.text is empty"), "{}", lines[2]);
    assert!(
        lines[3].contains(r#"unknown option "color""#),
        "{}",
        lines[3]
    );
    assert!(
        lines[4].contains("forever") || lines[4].contains("lifetime"),
        "{}",
        lines[4]
    );
    assert!(lines[5].contains("note.kind"), "{}", lines[5]);
    assert!(
        lines[6].contains(r#"unknown option "sleep""#),
        "{}",
        lines[6]
    );
    assert!(
        lines[7].contains("option wake must be a boolean"),
        "{}",
        lines[7]
    );
    assert!(fake.queued.lock().unwrap().is_empty());
}

/// A plugin may not wake a session until grants exist. The user's own files
/// may.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_users_files_may_wake_an_idle_session() {
    let (host, fake) = host();
    let code = r#"rb.on("tool.call", function(ctx)
      local ok, err = pcall(rb.inject.queue, { key = "k", text = "t" }, { wake = true })
      return { deny = ok and "queued" or tostring(err) }
    end)"#;
    load(&host, "plugin:p", code);
    let reason = say(&host, "s", "x").await;
    assert!(
        reason.contains("wake = true needs the wake grant"),
        "{reason}"
    );
    assert!(reason.contains("plugin:p"), "{reason}");
    assert!(fake.queued.lock().unwrap().is_empty());

    let (host, fake) = self::host();
    load(&host, "user", code);
    assert_eq!(say(&host, "s", "x").await, "queued");
    assert!(fake.queued.lock().unwrap()[0].3, "the wake went through");
}

#[test]
fn every_session_binding_has_a_descriptor() {
    let (host, _fake) = host();
    let coverage = rb_lua::doc::check(host.lua()).expect("check");
    assert!(coverage.is_complete(), "{coverage:#?}");
    let docs = rb_lua::doc::collect(host.lua()).unwrap();
    let session = docs.iter().find(|d| d.module == "rb.session").unwrap();
    let names: Vec<&str> = session.functions.iter().map(|f| f.name()).collect();
    for name in [
        "id",
        "append",
        "entries",
        "read_files",
        "set_title",
        "rewind",
    ] {
        assert!(names.contains(&name), "{name} in {names:?}");
    }
    assert!(docs.iter().any(|d| d.module == "rb.session.state"));
    assert!(docs.iter().any(|d| d.module == "rb.inject"));
}
