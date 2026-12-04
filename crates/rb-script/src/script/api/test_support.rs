//! What the tests of the host bindings share: a host with a context, plugins
//! that declare capabilities and grants, a recording `SessionHost`, and a way
//! to run Lua as a callback of the VM's actor, where waiting calls work.

use super::context::HostContext;
use super::host::{CompleteRequest, Completed, Notice, SpawnDone, SpawnRun};
use crate::script::{LuaHost, SessionHost};
use futures_util::future::BoxFuture;
use mlua::MultiValue;
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_lua::plugin_api::{KnownPlugin, PluginApi};
use rb_lua::runtime_path::PluginRoot;
use rb_schema::hook::NoteSpec;
use rb_schema::session::PluginEntry;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A host that serves `session` as its top-level session, with `data` and
/// `cwd` as its directories.
pub fn host_in(data: &std::path::Path, cwd: &std::path::Path) -> Arc<LuaHost> {
    let host = LuaHost::new().expect("host");
    host.set_context(HostContext {
        data_dir: Some(data.to_path_buf()),
        config_dir: Some(data.join("config")),
        home: Some(data.join("home")),
        cwd: Some(cwd.to_path_buf()),
        project_dir: Some(cwd.to_path_buf()),
        session_id: Some("s1".to_string()),
        dirs: Vec::new(),
    });
    host.set_exec(rb_tools::exec::Exec::local());
    Arc::new(host)
}

/// Tell the VM about plugins and what each declares: `(name, capabilities,
/// grants)`, as the JSON of a `PluginInfo`.
pub fn plugins(host: &LuaHost, declared: &[(&str, Value, Value)]) {
    PluginApi::of(host.lua()).set_plugins(
        declared
            .iter()
            .map(|(name, capabilities, grants)| KnownPlugin {
                name: name.to_string(),
                info: json!({ "capabilities": capabilities, "grants": grants }),
                root: PluginRoot::Dir(std::path::PathBuf::new()),
                opts: Default::default(),
            })
            .collect(),
    );
}

/// The same with options, for `$opt:<key>` placeholders.
pub fn plugin_with_options(
    host: &LuaHost,
    name: &str,
    capabilities: Value,
    options: serde_json::Map<String, Value>,
) {
    PluginApi::of(host.lua()).set_plugins(vec![KnownPlugin {
        name: name.to_string(),
        info: json!({ "capabilities": capabilities }),
        root: PluginRoot::Dir(std::path::PathBuf::new()),
        opts: options,
    }]);
}

/// A grant of `kind` for every id, approved.
pub fn grant(kind: &str) -> Value {
    json!({ "grant": kind, "id": "*", "state": "approved" })
}

/// Run `code` as a callback of the VM's actor in `session`. `owner` is
/// `user` or `plugin:<name>`. The result is what the chunk returned, as JSON
/// (`nil` is `null`).
pub async fn run_as(
    host: &LuaHost,
    owner: &str,
    session: &str,
    code: &str,
) -> Result<Value, CallError> {
    let actor = host.hooks.actor.clone();
    let root_owner = Owner::from_key(owner);
    let chunk = match &root_owner {
        Owner::Plugin(name) => rb_lua::attribution::chunk::bundled(name, "test.lua"),
        _ => rb_lua::attribution::chunk::user("test.lua"),
    };
    let spec = Callback {
        label: "test callback".to_string(),
        root: Root::new(root_owner, "test callback"),
        session: Some(session.to_string()),
        user_started: false,
        budget: Duration::from_secs(2),
        exceeded: "budget",
    };
    let code = code.to_string();
    let token = actor.scopes().callback_token(Some(session), false);
    actor
        .call(
            spec,
            token,
            Duration::from_secs(20),
            move |lua| {
                let function = lua.load(&code).set_name(chunk).into_function()?;
                Ok((function, MultiValue::new()))
            },
            |_, values| {
                let first = rb_lua::actor::first(values);
                rb_lua::json::from_lua(&first)
            },
        )
        .await
}

/// [`run_as`] where the callback must succeed.
pub async fn ok(host: &LuaHost, owner: &str, code: &str) -> Value {
    run_as(host, owner, "s1", code)
        .await
        .unwrap_or_else(|e| panic!("the callback failed: {e}"))
}

/// [`run_as`] where the callback must fail: the error's text.
pub async fn refused(host: &LuaHost, owner: &str, code: &str) -> String {
    match run_as(host, owner, "s1", code).await {
        Err(e) => e.to_string(),
        Ok(value) => panic!("expected an error, got {value}"),
    }
}

/// A `SessionHost` that records what the bindings ask and answers from a
/// script.
#[derive(Default)]
pub struct Recording {
    pub notices: Mutex<Vec<(String, String, Notice)>>,
    pub completions: Mutex<Vec<(String, String, CompleteRequest)>>,
    pub spawns: Mutex<Vec<(String, SpawnRun)>>,
    pub answer: Mutex<Option<Result<Completed, String>>>,
    pub spawn_answer: Mutex<Option<Result<SpawnDone, String>>>,
    pub spawn_delay: Mutex<Option<Duration>>,
    pub spawn_dropped: Arc<std::sync::atomic::AtomicBool>,
}

impl Recording {
    pub fn bind(host: &LuaHost) -> Arc<Self> {
        let recording = Arc::new(Self::default());
        host.bind_session_host(recording.clone());
        recording
    }
}

/// Marks a flag when dropped: a cancelled call drops its future.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl SessionHost for Recording {
    fn root_session(&self, session: &str) -> String {
        session.to_string()
    }

    fn entries(&self, _session: &str) -> Vec<PluginEntry> {
        Vec::new()
    }

    fn append(&self, _: &str, _: &str, _: &str, _: Value) -> Result<(), String> {
        Ok(())
    }

    fn state_get(&self, _: &str, _: &str, _: &str) -> Option<Value> {
        None
    }

    fn state_set(&self, _: &str, _: &str, _: &str, _: Value) -> Result<(), String> {
        Ok(())
    }

    fn read_files(
        &self,
        _: &str,
    ) -> BoxFuture<'static, Result<Vec<super::host::ReadFile>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn set_title(&self, _: &str, _: &str, _: &str) -> BoxFuture<'static, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn rewind(&self, _: &str, _: usize) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn prompt_report(
        &self,
        _: &str,
        _: Option<String>,
    ) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(Value::Null) })
    }

    fn queue_note(&self, _: &str, _: &str, _: NoteSpec, _: bool) -> Result<(), String> {
        Ok(())
    }

    fn emit(&self, _: &str, _: &str, _: &str, _: Value) -> Result<(), String> {
        Ok(())
    }

    fn notify(&self, session: &str, source: &str, notice: Notice) -> Result<(), String> {
        self.notices
            .lock()
            .unwrap()
            .push((session.into(), source.into(), notice));
        Ok(())
    }

    fn complete(
        &self,
        session: &str,
        owner: &str,
        request: CompleteRequest,
    ) -> BoxFuture<'static, Result<Completed, String>> {
        self.completions
            .lock()
            .unwrap()
            .push((session.into(), owner.into(), request));
        let answer = self.answer.lock().unwrap().clone();
        Box::pin(async move { answer.unwrap_or_else(|| Err("no answer was scripted".to_string())) })
    }

    fn spawn_run(
        &self,
        session: &str,
        run: SpawnRun,
    ) -> BoxFuture<'static, Result<SpawnDone, String>> {
        self.spawns.lock().unwrap().push((session.into(), run));
        let answer = self.spawn_answer.lock().unwrap().clone();
        let delay = *self.spawn_delay.lock().unwrap();
        let flag = self.spawn_dropped.clone();
        Box::pin(async move {
            let _flag = DropFlag(flag);
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            answer.unwrap_or_else(|| Err("no answer was scripted".to_string()))
        })
    }
}

/// A map of what a test knows, for assertions on JSON rows.
#[allow(dead_code)]
pub type Row = HashMap<String, Value>;
