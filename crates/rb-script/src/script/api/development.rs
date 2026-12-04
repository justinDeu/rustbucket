//! Durable development handler seam. Workflow policy remains in Lua.
use super::{Json, callback_session, host::Bridge};
use crate::development::{DevelopmentAction, DevelopmentOp};
use mlua::{Lua, Value};
use rb_lua::doc::{FnDoc, Phase, VmKind};
use std::sync::Arc;

pub fn install(lua: &Lua, bridge: Arc<Bridge>) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "development")?;
    for action in DevelopmentAction::ALL {
        let bridge = bridge.clone();
        let (name, what) = match action {
            DevelopmentAction::Submit => ("submit", "rb.development.submit"),
            DevelopmentAction::Status => ("status", "rb.development.status"),
            DevelopmentAction::Cancel => ("cancel", "rb.development.cancel"),
        };
        let function = rb_lua::actor::waiting_function(lua, what, move |lua, value: Value| {
            let session = callback_session(lua, what)?;
            // Arbitrary stages are execution authority, never a read-only process.
            let caller = super::authority::Caller::now(lua);
            let op = if action == DevelopmentAction::Submit {
                let request: rb_schema::ipc::development::DevelopmentSubmit =
                    serde_json::from_value(rb_lua::json::from_lua(&value)?)
                        .map_err(|e| super::fail(what, e))?;
                for stage in &request.stages {
                    super::access::check_process(lua, &caller, what, &stage.program)?;
                }
                DevelopmentOp::Submit(Box::new(request))
            } else {
                let Value::String(id) = value else {
                    return Err(super::fail(what, "expected operation id"));
                };
                let operation_id = id.to_str()?.to_string();
                match action {
                    DevelopmentAction::Status => DevelopmentOp::Status { operation_id },
                    _ => DevelopmentOp::Cancel { operation_id },
                }
            };
            let host = bridge.get(what)?;
            let run = host.development(&session, op);
            Ok(async move {
                let row = run.await?;
                serde_json::to_value(row)
                    .map(Json)
                    .map_err(|e| e.to_string())
            })
        })?;
        ns.set(name, function)?;
        rb_lua::doc::register(lua, FnDoc::sig(
            what,
            if action == DevelopmentAction::Submit { "fun(request: table): table" } else { "fun(operation_id: string): table" },
            match action {
                DevelopmentAction::Submit => "Submit a permission-gated durable development workflow from a session callback. Declared source files are copied into a bounded private working directory. Stages outlive client disconnects; interrupted work is never replayed. Never installs or activates candidates.",
                DevelopmentAction::Status => "Read the callback session's durable development operation status.",
                DevelopmentAction::Cancel => "Persist cancellation intent for the callback session's development operation and kill its process group. The returned cancelled state may precede reaping.",
            },
        ).phase(Phase::Run).vms(&[VmKind::Session]))?;
    }
    Ok(())
}
