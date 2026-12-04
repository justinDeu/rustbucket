//! The engine's handoff against a session VM: only a stuck Lua thread the
//! engine owns refuses a drain, and the drain recovers once it is released.

use crate::script::LuaHost;
use crate::testing::{build_engine, fake_config};
use rb_agent::hooks::Hooks;
use rb_schema::hook::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn run(host: &LuaHost, init: &str) {
    host.set_hook_owner("user");
    host.run_user_init(std::path::Path::new("init.lua"), init)
        .expect("init runs");
}

fn call(session: &str, tool: &str, id: &str) -> ToolRunCtx {
    ToolRunCtx {
        call: ToolCallCtx {
            session_id: session.into(),
            turn_id: "t1".into(),
            tool: tool.into(),
            tool_use_id: id.into(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_checks_only_owned_stuck_lua_threads_and_recovers_after_release() {
    struct Release(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            let (ready, changed) = &*self.0;
            *ready.lock().unwrap() = true;
            changed.notify_all();
        }
    }
    for owned in [false, true] {
        let app = build_engine(fake_config()).unwrap();
        let host = LuaHost::with_watchdog_grace(Duration::from_millis(20))
            .unwrap()
            .with_hook_budget(Duration::from_millis(10));
        host.load_bundled().unwrap();
        if owned {
            host.bind_lifecycle(&app.lifecycle);
        }
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let release = Release(gate.clone());
        let block = host
            .lua()
            .create_function(move |_, ()| {
                let (ready, changed) = &*gate;
                let mut released = ready.lock().unwrap();
                while !*released {
                    released = changed.wait(released).unwrap();
                }
                Ok(())
            })
            .unwrap();
        host.lua()
            .globals()
            .set("hold_until_release", block)
            .unwrap();
        run(
            &host,
            r#"rb.on("tool.call", function() hold_until_release() end, {guard=true, id="held"})"#,
        );
        let health = host.actor_health();
        let verdict = tokio::time::timeout(
            Duration::from_secs(5),
            host.tool_call(&call("s", "shell", "held")),
        )
        .await
        .unwrap();
        assert!(matches!(verdict, ToolVerdict::Deny { .. }));
        assert!(health.is_stuck());
        assert_eq!(app.lifecycle.has_stuck_actor(), owned);
        let generation = app.begin_handoff().unwrap();
        let result = app.drain_handoff(generation, Duration::from_secs(2)).await;
        assert_eq!(result.is_err(), owned, "only owned stuck work blocks drain");
        app.abort_handoff();
        drop(release);
        tokio::time::timeout(Duration::from_secs(5), async {
            while health.is_stuck() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let generation = app.begin_handoff().unwrap();
        app.drain_handoff(generation, Duration::from_secs(2))
            .await
            .unwrap();
        app.abort_handoff();
    }
}
