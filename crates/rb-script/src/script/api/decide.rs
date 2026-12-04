//! A mode's `decide` function (`rb.opt.permissions.modes.<name>.decide`): the
//! escape hatch the gate calls once for a call no rule settled. It answers
//! `"allow"`, `"review"`, `"ask"`, `"deny"` or nil (go on). The function runs
//! as a callback on the session VM's actor, under the owner that wrote the
//! option, with 100 ms of CPU and one second of waiting.

use crate::script::actor::ActorLink;
use mlua::{Lua, MultiValue, RegistryKey, Value};
use rb_lua::actor::Callback;
use rb_lua::attribution::{Owner, Root};
use rb_tools::permissions::request::PermissionRequest;
use rb_tools::permissions::{Decided, ModeDecider};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const BUDGET: Duration = Duration::from_millis(100);
const WAIT: Duration = Duration::from_secs(1);
const EXCEEDED: &str = "the decide function ran past its 100 ms budget";

pub struct LuaDecider {
    actor: ActorLink,
    key: Arc<RegistryKey>,
    owner: Owner,
    mode: String,
}

impl std::fmt::Debug for LuaDecider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LuaDecider({})", self.mode)
    }
}

impl LuaDecider {
    pub fn new(lua: &Lua, function: mlua::Function, owner: Owner, mode: &str) -> Option<Self> {
        Some(Self {
            actor: ActorLink::of(lua)?,
            key: Arc::new(lua.create_registry_value(function).ok()?),
            owner,
            mode: mode.to_string(),
        })
    }
}

/// The table the function reads: the request as the rules see it, with the
/// shell line (`command`) and the tool name as plain strings.
fn request_table(lua: &Lua, request: &PermissionRequest) -> mlua::Result<Value> {
    let Value::Table(table) = rb_lua::json::ser_to_lua(lua, request)? else {
        return Err(mlua::Error::RuntimeError("request is not a table".into()));
    };
    table.set("tool", request.tool.as_str())?;
    match &request.command {
        Some(command) => table.set("command", command.raw.as_str())?,
        None => table.set("command", Value::Nil)?,
    }
    Ok(Value::Table(table))
}

fn verdict(value: Value) -> Result<Option<Decided>, String> {
    match value {
        Value::Nil => Ok(None),
        Value::String(word) => match &*word.to_string_lossy() {
            "allow" => Ok(Some(Decided::Allow)),
            "review" => Ok(Some(Decided::Review)),
            "ask" => Ok(Some(Decided::Ask)),
            "deny" => Ok(Some(Decided::Deny)),
            other => Err(format!(
                "returned {other:?}; expected allow, review, ask, deny or nil"
            )),
        },
        other => Err(format!(
            "returned a {}; expected allow, review, ask, deny or nil",
            other.type_name()
        )),
    }
}

#[async_trait::async_trait]
impl ModeDecider for LuaDecider {
    async fn decide(&self, request: &PermissionRequest) -> Result<Option<Decided>, String> {
        if self.actor.is_dead() {
            return Err("the Lua VM stopped responding".into());
        }
        let callback = Callback {
            label: format!("decide of mode {}", self.mode),
            root: Root::new(self.owner.clone(), format!("decide of mode {}", self.mode)),
            session: Some(request.session_id.clone()),
            user_started: false,
            budget: BUDGET,
            exceeded: EXCEEDED,
        };
        let key = self.key.clone();
        let asked = request.clone();
        self.actor
            .call(
                callback,
                CancellationToken::new(),
                WAIT,
                move |lua| {
                    let function = lua.registry_value(&key)?;
                    let table = request_table(lua, &asked)?;
                    Ok((function, MultiValue::from_iter([table])))
                },
                |_, values| Ok(verdict(rb_lua::actor::first(values))),
            )
            .await
            .map_err(|e| format!("decide failed: {e:?}"))?
    }
}
