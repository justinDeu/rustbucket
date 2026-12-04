//! The context of one event as its handlers are given it.
//!
//! An event's context is a Rust value. A handler is first asked whether it
//! wants the call: its filter reads a few fields ([`FACTS`]), taken from the
//! value without touching the rest. Only then is the value copied, once per
//! event, into a [`HookCtx`] the handlers share. A Lua handler gets it
//! converted straight into a table on the VM's thread, with no JSON tree in
//! between. A command hook gets the JSON.
//!
//! A handler may name the top-level fields it reads (`fields`, [`Project`]):
//! the others never reach it.

use rb_schema::hook::HookEvent;
use serde::Serialize;
use serde::ser::{self, Impossible, SerializeMap, SerializeStruct, Serializer};
use serde_json::Value;
use std::sync::{Arc, Mutex};

/// The fields the host reads of a context before it calls a handler: the
/// filter's `tool`, `agent` and `mode`, and the session it runs as.
const FACTS: &[&str] = &["tool", "agent", "mode", "session_id"];

/// What a context is to a handler: a Lua table or a JSON object.
pub trait CtxData: Send + Sync + 'static {
    /// The context as a Lua value, with only `fields` when they are given.
    fn to_lua(&self, lua: &mlua::Lua, fields: Option<&[String]>) -> mlua::Result<mlua::Value>;

    /// The context as JSON, with only `fields` when they are given.
    fn to_json(&self, fields: Option<&[String]>) -> Value;
}

impl<T: Serialize + Send + Sync + 'static> CtxData for T {
    fn to_lua(&self, lua: &mlua::Lua, fields: Option<&[String]>) -> mlua::Result<mlua::Value> {
        match fields {
            None => rb_lua::json::ser_to_lua(lua, self),
            Some(keep) => rb_lua::json::ser_to_lua(lua, &Project::new(self, keep)),
        }
    }

    fn to_json(&self, fields: Option<&[String]>) -> Value {
        let value = match fields {
            None => serde_json::to_value(self),
            Some(keep) => serde_json::to_value(Project::new(self, keep)),
        };
        value.unwrap_or(Value::Null)
    }
}

/// One event's context for one handler: the shared copy, what the host read
/// of it, and the fields the handler asked for.
#[derive(Clone)]
pub struct HookCtx {
    /// Put in the context as `event`. A daemon event's context is given as
    /// it is.
    event: Option<&'static str>,
    data: Arc<dyn CtxData>,
    facts: Arc<Value>,
    fields: Option<Arc<[String]>>,
}

impl HookCtx {
    /// The context of `event`, copied from `ctx`.
    pub fn new<C: Serialize + Clone + Send + Sync + 'static>(event: HookEvent, ctx: &C) -> Self {
        Self {
            event: Some(event.name()),
            facts: Arc::new(facts_of(ctx)),
            data: Arc::new(ctx.clone()),
            fields: None,
        }
    }

    /// A context given to its handlers as it is, with no `event` added.
    pub fn raw(ctx: Value) -> Self {
        Self {
            event: None,
            facts: Arc::new(facts_of(&ctx)),
            data: Arc::new(ctx),
            fields: None,
        }
    }

    /// This context with only `fields`, or all of it.
    pub fn only(mut self, fields: Option<Arc<[String]>>) -> Self {
        self.fields = fields;
        self
    }

    /// The fields the host reads ([`FACTS`]), as a JSON object.
    pub fn facts(&self) -> &Value {
        &self.facts
    }

    /// The session that fired the event.
    pub fn session_id(&self) -> Option<&str> {
        self.facts.get("session_id").and_then(Value::as_str)
    }

    /// The context as a Lua table, `event` included. A context that is not
    /// an object (a spec may fire one) gets no `event`.
    pub fn to_lua(&self, lua: &mlua::Lua) -> mlua::Result<mlua::Value> {
        let value = self.data.to_lua(lua, self.fields.as_deref())?;
        if let (Some(event), mlua::Value::Table(table)) = (self.event, &value) {
            // An array carries the array marker. An object has no metatable.
            if table.metatable().is_none() {
                table.raw_set("event", event)?;
            }
        }
        Ok(value)
    }

    /// The context as JSON, `event` included.
    pub fn to_json(&self) -> Value {
        let mut value = self.data.to_json(self.fields.as_deref());
        if let (Some(event), Value::Object(map)) = (self.event, &mut value) {
            map.insert("event".to_string(), Value::String(event.to_string()));
        }
        value
    }
}

/// [`FACTS`] of `ctx`, as a JSON object.
fn facts_of(ctx: &impl Serialize) -> Value {
    serde_json::to_value(Project::new(ctx, FACTS)).unwrap_or(Value::Null)
}

/// The context of the event in flight, made once and shared by the handlers
/// of one dispatch. A handler whose answer changes the context the next one
/// sees (a rewritten input, a patched result) clears it.
#[derive(Default)]
pub struct SharedCtx {
    slot: Mutex<Option<Slot>>,
}

struct Slot {
    event: HookEvent,
    /// Where the context lives. A dispatch fires one context, which outlives
    /// it, so the address names it.
    at: usize,
    facts: Arc<Value>,
    data: Option<Arc<dyn CtxData>>,
}

impl SharedCtx {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// What the host reads of `ctx`, made once.
    pub fn facts<C: Serialize>(&self, event: HookEvent, ctx: &C) -> Arc<Value> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let at = std::ptr::from_ref(ctx).addr();
        match slot.as_ref() {
            Some(held) if held.event == event && held.at == at => held.facts.clone(),
            _ => {
                let facts = Arc::new(facts_of(ctx));
                *slot = Some(Slot {
                    event,
                    at,
                    facts: facts.clone(),
                    data: None,
                });
                facts
            }
        }
    }

    /// The context of `event` for its handlers, copied from `ctx` once.
    pub fn ctx<C: Serialize + Clone + Send + Sync + 'static>(
        &self,
        event: HookEvent,
        ctx: &C,
    ) -> HookCtx {
        let facts = self.facts(event, ctx);
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let data = match slot.as_mut() {
            Some(held) => held
                .data
                .get_or_insert_with(|| Arc::new(ctx.clone()))
                .clone(),
            None => Arc::new(ctx.clone()),
        };
        HookCtx {
            event: Some(event.name()),
            data,
            facts,
            fields: None,
        }
    }

    /// Forget the context: the next handler sees a changed one.
    pub fn clear(&self) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// `value` serialized with only the top-level fields `keep` names. What a
/// kept field holds goes whole. A field that is left out is never
/// serialized, so it costs nothing.
pub struct Project<'a, T: ?Sized, K> {
    value: &'a T,
    keep: &'a [K],
}

impl<'a, T: ?Sized, K> Project<'a, T, K> {
    pub fn new(value: &'a T, keep: &'a [K]) -> Self {
        Self { value, keep }
    }
}

impl<T: Serialize + ?Sized, K: AsRef<str>> Serialize for Project<'_, T, K> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(Top {
            inner: serializer,
            keep: self.keep,
        })
    }
}

fn kept<K: AsRef<str>>(keep: &[K], name: &str) -> bool {
    keep.iter().any(|key| key.as_ref() == name)
}

/// The serializer of the top level: a struct or a map leaves out the fields
/// that are not kept, anything else passes through.
struct Top<'a, S, K> {
    inner: S,
    keep: &'a [K],
}

macro_rules! pass {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {
        $(
            fn $method(self, $($arg: $ty),*) -> Result<S::Ok, S::Error> {
                self.inner.$method($($arg),*)
            }
        )*
    };
}

impl<'a, S: Serializer, K: AsRef<str>> Serializer for Top<'a, S, K> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = S::SerializeSeq;
    type SerializeTuple = S::SerializeTuple;
    type SerializeTupleStruct = S::SerializeTupleStruct;
    type SerializeTupleVariant = S::SerializeTupleVariant;
    type SerializeMap = TopMap<'a, S::SerializeMap, K>;
    type SerializeStruct = TopStruct<'a, S::SerializeStruct, K>;
    type SerializeStructVariant = S::SerializeStructVariant;

    pass! {
        serialize_bool(v: bool);
        serialize_i8(v: i8);
        serialize_i16(v: i16);
        serialize_i32(v: i32);
        serialize_i64(v: i64);
        serialize_i128(v: i128);
        serialize_u8(v: u8);
        serialize_u16(v: u16);
        serialize_u32(v: u32);
        serialize_u64(v: u64);
        serialize_u128(v: u128);
        serialize_f32(v: f32);
        serialize_f64(v: f64);
        serialize_char(v: char);
        serialize_str(v: &str);
        serialize_bytes(v: &[u8]);
        serialize_none();
        serialize_unit();
        serialize_unit_struct(name: &'static str);
        serialize_unit_variant(name: &'static str, index: u32, variant: &'static str);
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<S::Ok, S::Error> {
        self.inner.serialize_some(value)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.inner.serialize_newtype_struct(name, value)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.inner
            .serialize_newtype_variant(name, index, variant, value)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<S::SerializeSeq, S::Error> {
        self.inner.serialize_seq(len)
    }

    fn serialize_tuple(self, len: usize) -> Result<S::SerializeTuple, S::Error> {
        self.inner.serialize_tuple(len)
    }

    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<S::SerializeTupleStruct, S::Error> {
        self.inner.serialize_tuple_struct(name, len)
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<S::SerializeTupleVariant, S::Error> {
        self.inner
            .serialize_tuple_variant(name, index, variant, len)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, S::Error> {
        Ok(TopMap {
            inner: self
                .inner
                .serialize_map(len.map(|len| len.min(self.keep.len())))?,
            keep: self.keep,
            skip: false,
        })
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, S::Error> {
        Ok(TopStruct {
            inner: self
                .inner
                .serialize_struct(name, len.min(self.keep.len()))?,
            keep: self.keep,
        })
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<S::SerializeStructVariant, S::Error> {
        self.inner
            .serialize_struct_variant(name, index, variant, len)
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct TopStruct<'a, M, K> {
    inner: M,
    keep: &'a [K],
}

impl<M: SerializeStruct, K: AsRef<str>> SerializeStruct for TopStruct<'_, M, K> {
    type Ok = M::Ok;
    type Error = M::Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), M::Error> {
        if kept(self.keep, key) {
            self.inner.serialize_field(key, value)
        } else {
            Ok(())
        }
    }

    fn skip_field(&mut self, key: &'static str) -> Result<(), M::Error> {
        self.inner.skip_field(key)
    }

    fn end(self) -> Result<M::Ok, M::Error> {
        self.inner.end()
    }
}

/// A map is how serde writes a struct with a flattened field.
struct TopMap<'a, M, K> {
    inner: M,
    keep: &'a [K],
    /// The key just given is left out, and so is its value.
    skip: bool,
}

impl<M: SerializeMap, K: AsRef<str>> SerializeMap for TopMap<'_, M, K> {
    type Ok = M::Ok;
    type Error = M::Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), M::Error> {
        self.skip = !key_kept(self.keep, key);
        if self.skip {
            Ok(())
        } else {
            self.inner.serialize_key(key)
        }
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), M::Error> {
        if self.skip {
            Ok(())
        } else {
            self.inner.serialize_value(value)
        }
    }

    fn serialize_entry<Q: Serialize + ?Sized, V: Serialize + ?Sized>(
        &mut self,
        key: &Q,
        value: &V,
    ) -> Result<(), M::Error> {
        if key_kept(self.keep, key) {
            self.inner.serialize_entry(key, value)
        } else {
            Ok(())
        }
    }

    fn end(self) -> Result<M::Ok, M::Error> {
        self.inner.end()
    }
}

/// Whether `key` is a string `keep` names.
fn key_kept<K: AsRef<str>, Q: Serialize + ?Sized>(keep: &[K], key: &Q) -> bool {
    key.serialize(KeyKept(keep)).unwrap_or(false)
}

/// Reads a map key: `true` for a kept string, `false` for anything else.
struct KeyKept<'a, K>(&'a [K]);

macro_rules! not_a_name {
    ($($method:ident($($ty:ty),*);)*) => {
        $(
            fn $method(self, $(_: $ty),*) -> Result<bool, serde_json::Error> {
                Ok(false)
            }
        )*
    };
}

fn no_name<T>() -> Result<T, serde_json::Error> {
    Err(ser::Error::custom("not a field name"))
}

impl<K: AsRef<str>> Serializer for KeyKept<'_, K> {
    type Ok = bool;
    type Error = serde_json::Error;
    type SerializeSeq = Impossible<bool, serde_json::Error>;
    type SerializeTuple = Impossible<bool, serde_json::Error>;
    type SerializeTupleStruct = Impossible<bool, serde_json::Error>;
    type SerializeTupleVariant = Impossible<bool, serde_json::Error>;
    type SerializeMap = Impossible<bool, serde_json::Error>;
    type SerializeStruct = Impossible<bool, serde_json::Error>;
    type SerializeStructVariant = Impossible<bool, serde_json::Error>;

    fn serialize_str(self, name: &str) -> Result<bool, serde_json::Error> {
        Ok(kept(self.0, name))
    }

    not_a_name! {
        serialize_bool(bool);
        serialize_i8(i8);
        serialize_i16(i16);
        serialize_i32(i32);
        serialize_i64(i64);
        serialize_u8(u8);
        serialize_u16(u16);
        serialize_u32(u32);
        serialize_u64(u64);
        serialize_f32(f32);
        serialize_f64(f64);
        serialize_char(char);
        serialize_bytes(&[u8]);
        serialize_none();
        serialize_unit();
        serialize_unit_struct(&'static str);
        serialize_unit_variant(&'static str, u32, &'static str);
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _: &T) -> Result<bool, serde_json::Error> {
        Ok(false)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<bool, serde_json::Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<bool, serde_json::Error> {
        Ok(false)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, serde_json::Error> {
        no_name()
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, serde_json::Error> {
        no_name()
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, serde_json::Error> {
        no_name()
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, serde_json::Error> {
        no_name()
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, serde_json::Error> {
        no_name()
    }

    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, serde_json::Error> {
        no_name()
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, serde_json::Error> {
        no_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::hook::{ToolCallCtx, ToolResultCtx};
    use serde_json::json;

    fn result() -> ToolResultCtx {
        ToolResultCtx {
            call: ToolCallCtx {
                session_id: "s".into(),
                turn_id: "t".into(),
                tool: "read_file".into(),
                tool_use_id: "c1".into(),
                input: json!({"path": "a"}),
                cwd: "/w".into(),
                agent: None,
                mode: "regular".into(),
                category: "read".into(),
                resources: vec![],
                command: None,
                mcp: None,
            },
            output: "big".into(),
            is_error: false,
            duration_ms: 1,
            truncated: false,
            modified_by: vec![],
        }
    }

    #[test]
    fn a_projection_keeps_only_the_named_top_level_fields() {
        // A flattened struct serializes as a map: the names reach through it.
        let keep = ["tool", "input", "is_error", "nope"];
        assert_eq!(
            serde_json::to_value(Project::new(&result(), &keep)).unwrap(),
            json!({"tool": "read_file", "input": {"path": "a"}, "is_error": false})
        );
        // A plain struct and a JSON object.
        let value = json!({"a": {"b": 1}, "c": 2});
        assert_eq!(
            serde_json::to_value(Project::new(&value, &["a"])).unwrap(),
            json!({"a": {"b": 1}})
        );
        let start = rb_schema::hook::TurnStartCtx {
            session_id: "s".into(),
            turn_id: "t".into(),
            origin: rb_schema::hook::TurnOrigin::Client,
        };
        assert_eq!(
            serde_json::to_value(Project::new(&start, &["origin"])).unwrap(),
            json!({"origin": "client"})
        );
        // What is not an object passes through.
        assert_eq!(
            serde_json::to_value(Project::new(&json!([1, 2]), &["a"])).unwrap(),
            json!([1, 2])
        );
    }

    #[test]
    fn the_facts_are_the_fields_the_host_reads() {
        let ctx = HookCtx::new(HookEvent::ToolResult, &result());
        assert_eq!(
            ctx.facts(),
            &json!({"tool": "read_file", "mode": "regular", "session_id": "s"})
        );
        assert_eq!(ctx.session_id(), Some("s"));
    }

    #[test]
    fn a_shared_context_is_made_once_per_event_and_cleared_on_change() {
        let shared = SharedCtx::new();
        let ctx = result();
        let first = shared.ctx(HookEvent::ToolResult, &ctx);
        let second = shared.ctx(HookEvent::ToolResult, &ctx);
        assert!(Arc::ptr_eq(&first.data, &second.data));
        assert!(Arc::ptr_eq(&first.facts, &second.facts));
        // Another event at the same place is another context.
        let other = shared.ctx(HookEvent::ToolCall, &ctx);
        assert!(!Arc::ptr_eq(&first.data, &other.data));
        shared.clear();
        let after = shared.ctx(HookEvent::ToolCall, &ctx);
        assert!(!Arc::ptr_eq(&other.data, &after.data));
    }

    #[test]
    fn the_json_form_has_the_event_and_the_fields_asked_for() {
        let ctx = HookCtx::new(HookEvent::ToolResult, &result());
        assert_eq!(ctx.to_json()["event"], "tool.result");
        assert_eq!(ctx.to_json()["output"], "big");
        let only = ctx.only(Some(Arc::from(vec!["tool".to_string()])));
        assert_eq!(
            only.to_json(),
            json!({"tool": "read_file", "event": "tool.result"})
        );
        // A daemon event's context goes as it is.
        assert_eq!(HookCtx::raw(json!({"a": 1})).to_json(), json!({"a": 1}));
    }
}
