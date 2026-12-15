//! `rb.ui.on` and `rb.ui.off`: handlers for what happens in the client.
//!
//! Handlers are passive. They run one after another in the order of their
//! priority (lower first, default 50), then of registration, each under the
//! command deadline. One that fails costs only itself.

use super::super::*;
use super::spec;
use super::statusline::ui_doc;
use mlua::{UserData, UserDataFields, UserDataMethods};
use rb_lua::doc::{Phase, bind};

/// The events of lua-api 3.6, and those of a daemon swap and the update
/// check.
pub const UI_EVENTS: [&str; 26] = [
    "ui.ready",
    "session.opened",
    "server.event",
    "message.added",
    "turn.started",
    "turn.finished",
    "approval.requested",
    "question.raised",
    "mode.changed",
    "colorscheme",
    "plugin.event",
    "notice",
    "resize",
    "focus",
    "keys.pending",
    "keys.done",
    "update.available",
    "update.staged",
    "update.installed",
    "daemon.build_changed",
    "daemon.swap.requested",
    "daemon.swap.waiting",
    "daemon.swap.switching",
    "daemon.swap.committed",
    "daemon.swap.rolled_back",
    "daemon.swap.cancelled",
];

const DEFAULT_PRIORITY: i64 = 50;

#[derive(Clone, Debug)]
pub struct EventHandler {
    pub id: u64,
    pub event: String,
    pub callback: String,
    pub priority: i64,
    /// For `server.event`: the variants it wants.
    pub types: Vec<String>,
    pub owner: String,
}

#[derive(Default)]
pub struct EventHandlers {
    list: Vec<EventHandler>,
    next: u64,
}

impl EventHandlers {
    /// How many handlers listen for `event`. For a test that checks none
    /// stays behind.
    pub fn count(&self, event: &str) -> usize {
        self.list.iter().filter(|h| h.event == event).count()
    }

    /// The handlers of `event` in the order they run. For `server.event`
    /// only the ones that listed `variant`.
    fn matching(&self, event: &str, variant: Option<&str>) -> Vec<EventHandler> {
        let mut found: Vec<EventHandler> = self
            .list
            .iter()
            .filter(|h| h.event == event)
            .filter(|h| match variant {
                Some(variant) => h.types.iter().any(|t| t == variant),
                None => true,
            })
            .cloned()
            .collect();
        found.sort_by_key(|h| (h.priority, h.id));
        found
    }

    fn remove(&mut self, id: u64) -> Option<EventHandler> {
        let at = self.list.iter().position(|h| h.id == id)?;
        Some(self.list.remove(at))
    }

    fn contains(&self, id: u64) -> bool {
        self.list.iter().any(|h| h.id == id)
    }
}

/// What `rb.ui.on` returns.
struct HookHandle {
    id: u64,
    registries: UiRegistries,
}

fn remove_handler(registries: &UiRegistries, id: u64) {
    let removed = registries.events.lock().ok().and_then(|mut e| e.remove(id));
    if let Some(handler) = removed
        && let Ok(mut callbacks) = registries.callbacks.lock()
    {
        callbacks.remove(&handler.callback);
    }
}

impl UserData for HookHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(format!("ui-hook-{}", this.id)));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| {
            remove_handler(&this.registries, this.id);
            Ok(())
        });
        methods.add_meta_method("__tostring", |_, this, ()| {
            Ok(format!("ui-hook-{}", this.id))
        });
    }
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.on",
            "fun(event: string, fn: fun(ctx: table), opts: { priority: integer?, types: string[]? }?): table",
            "Run a function when something happens in the client: ui.ready, session.opened, server.event, message.added, turn.started, turn.finished, approval.requested, question.raised, mode.changed, colorscheme, plugin.event, notice, resize, focus, keys.pending or keys.done. `colorscheme` fires after a theme switch with `ctx.theme` naming the new theme and `ctx.from` the old one. `server.event` needs `opts.types`, the names of the server events wanted. Lower priority runs first, default 50. Returns a handle with `id` and `remove()`.",
        )
        .phase(Phase::Reg),
        move |lua, (event, func, opts): (String, mlua::Function, Option<Table>)| {
            let who = "rb.ui.on";
            if !UI_EVENTS.contains(&event.as_str()) {
                return Err(spec::error(
                    who,
                    format!("unknown event {event:?} (expected one of {})", UI_EVENTS.join(", ")),
                ));
            }
            let (mut priority, mut types) = (DEFAULT_PRIORITY, Vec::new());
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["priority", "types"])?;
                priority = spec::integer(opts, who, "priority")?.unwrap_or(DEFAULT_PRIORITY);
                if let Some(list) = spec::table(opts, who, "types")? {
                    for entry in list.sequence_values::<Value>() {
                        match entry? {
                            Value::String(name) if !name.as_bytes().is_empty() => {
                                types.push(name.to_str()?.to_string());
                            }
                            other => {
                                return Err(spec::error(
                                    who,
                                    format!(
                                        "field 'types' lists server event names, got {}",
                                        spec::describe(&other)
                                    ),
                                ));
                            }
                        }
                    }
                }
            }
            if event == "server.event" && types.is_empty() {
                return Err(spec::error(
                    who,
                    "server.event needs opts.types, the names of the server events wanted",
                ));
            }
            if event != "server.event" && !types.is_empty() {
                return Err(spec::error(who, "opts.types applies to server.event only"));
            }
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            let mut events = regs.events.lock().map_err(lock_err)?;
            events.next += 1;
            let id = events.next;
            let callback = format!("event.{id}");
            regs.callbacks
                .lock()
                .map_err(lock_err)?
                .register(lua, callback.clone(), func)?;
            events.list.push(EventHandler {
                id,
                event,
                callback,
                priority,
                types,
                owner,
            });
            Ok(HookHandle {
                id,
                registries: regs.clone(),
            })
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.off",
            "fun(handle: table)",
            "Remove a handler `rb.ui.on` returned.",
        ),
        move |_, handle: Value| {
            let not_a_handle = || spec::error("rb.ui.off", "expected a handle from rb.ui.on");
            let Value::UserData(handle) = handle else {
                return Err(not_a_handle());
            };
            let handle = handle.borrow::<HookHandle>().map_err(|_| not_a_handle())?;
            remove_handler(&regs, handle.id);
            Ok(())
        },
    )
}

/// The name of the variant `event` is, found without serializing its fields:
/// a stream delta costs nothing, and the transcript of `SessionOpened` is not
/// walked. Serde hands the name to the serializer before any field, and the
/// serializer stops there.
pub fn variant_name<T: serde::Serialize>(event: &T) -> Option<&'static str> {
    use serde::ser::{self, Impossible};

    #[derive(Debug)]
    struct Found(Option<&'static str>);
    impl std::fmt::Display for Found {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("variant found")
        }
    }
    impl std::error::Error for Found {}
    impl ser::Error for Found {
        fn custom<T: std::fmt::Display>(_: T) -> Self {
            Found(None)
        }
    }

    struct Names;
    macro_rules! not_a_variant {
        ($($method:ident($($arg:ty),*))*) => {
            $(fn $method(self, $(_: $arg),*) -> Result<Self::Ok, Found> {
                Err(Found(None))
            })*
        };
    }
    impl ser::Serializer for Names {
        type Ok = ();
        type Error = Found;
        type SerializeSeq = Impossible<(), Found>;
        type SerializeTuple = Impossible<(), Found>;
        type SerializeTupleStruct = Impossible<(), Found>;
        type SerializeTupleVariant = Impossible<(), Found>;
        type SerializeMap = Impossible<(), Found>;
        type SerializeStruct = Impossible<(), Found>;
        type SerializeStructVariant = Impossible<(), Found>;

        not_a_variant! {
            serialize_bool(bool) serialize_i8(i8) serialize_i16(i16) serialize_i32(i32)
            serialize_i64(i64) serialize_u8(u8) serialize_u16(u16) serialize_u32(u32)
            serialize_u64(u64) serialize_f32(f32) serialize_f64(f64) serialize_char(char)
            serialize_str(&str) serialize_bytes(&[u8]) serialize_unit()
            serialize_unit_struct(&'static str)
        }

        fn serialize_none(self) -> Result<(), Found> {
            Err(Found(None))
        }
        fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<(), Found> {
            Err(Found(None))
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
        ) -> Result<(), Found> {
            Err(Found(Some(variant)))
        }
        fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            _: &T,
        ) -> Result<(), Found> {
            Err(Found(None))
        }
        fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: &T,
        ) -> Result<(), Found> {
            Err(Found(Some(variant)))
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Found> {
            Err(Found(None))
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Found> {
            Err(Found(None))
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, Found> {
            Err(Found(None))
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, Found> {
            Err(Found(Some(variant)))
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Found> {
            Err(Found(None))
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, Found> {
            Err(Found(None))
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            variant: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, Found> {
            Err(Found(Some(variant)))
        }
    }

    match event.serialize(Names) {
        Err(Found(name)) => name,
        Ok(()) => None,
    }
}

/// A handler that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandlerError {
    pub owner: String,
    pub event: String,
    pub message: String,
}

impl UiLuaHost {
    /// Whether any handler wants `event`.
    pub fn wants_event(&self, event: &str) -> bool {
        self.registries
            .events
            .lock()
            .map(|events| events.list.iter().any(|h| h.event == event))
            .unwrap_or(false)
    }

    /// Whether any `server.event` handler listed `variant`.
    pub fn wants_server_event(&self, variant: &str) -> bool {
        self.registries
            .events
            .lock()
            .map(|events| {
                events
                    .list
                    .iter()
                    .any(|h| h.event == "server.event" && h.types.iter().any(|t| t == variant))
            })
            .unwrap_or(false)
    }

    /// Run the handlers of `event` with `ctx` (an object) and the name of the
    /// event in `ctx.event`. `variant` names the server event for
    /// `server.event`. Returns what failed.
    pub fn fire_event(
        &self,
        event: &str,
        ctx: serde_json::Value,
        variant: Option<&str>,
    ) -> Vec<HandlerError> {
        let handlers = match self.registries.events.lock() {
            Ok(events) => events.matching(event, variant),
            Err(_) => return Vec::new(),
        };
        let mut errors = Vec::new();
        for handler in handlers {
            // An earlier handler may have removed this one.
            let alive = self
                .registries
                .events
                .lock()
                .map(|events| events.contains(handler.id))
                .unwrap_or(false);
            if !alive {
                continue;
            }
            if let Err(e) = self.run_handler(&handler, event, &ctx) {
                errors.push(HandlerError {
                    owner: handler.owner.clone(),
                    event: event.to_string(),
                    message: e.to_string(),
                });
            }
        }
        errors
    }

    fn run_handler(
        &self,
        handler: &EventHandler,
        event: &str,
        ctx: &serde_json::Value,
    ) -> Result<()> {
        self.call_registered(&handler.callback, Some(event), ctx)
    }

    /// The msg layer's claim on the host's notices, if one stands.
    pub fn msg_claim(&self) -> Option<MsgClaim> {
        self.registries
            .msg_claim
            .lock()
            .ok()
            .and_then(|slot| slot.claim())
    }

    /// Hand one host notice to the claiming msg layer. An error says the
    /// claim's function failed, and the caller falls back to the native
    /// toast for that notice.
    pub fn call_msg_claim(&self, claim: &MsgClaim, ctx: &serde_json::Value) -> Result<()> {
        self.call_registered(&claim.callback, None, ctx)
    }

    /// Call the registered function under `id` with `ctx` (an object), under
    /// the command deadline. `event`, when given, is the name the handler
    /// hears in `ctx.event`.
    fn call_registered(
        &self,
        id: &str,
        event: Option<&str>,
        ctx: &serde_json::Value,
    ) -> Result<()> {
        let func = self
            .registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, id)
            .map_err(lua_err)?
            .ok_or_else(|| anyhow!("handler callback '{id}' not found"))?;
        let table = match json_to_lua_value(&self.lua, ctx).map_err(lua_err)? {
            Value::Table(table) => table,
            _ => self.lua.create_table().map_err(lua_err)?,
        };
        if let Some(event) = event {
            table.set("event", event).map_err(lua_err)?;
        }
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        with_deadline(&self.lua, deadline, || func.call::<()>(table)).map_err(|e| anyhow!("{e}"))
    }
}
