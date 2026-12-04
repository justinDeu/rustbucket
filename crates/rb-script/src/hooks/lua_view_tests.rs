//! What a Lua handler sees of a hook context, pinned: `null` against an
//! absent key, an empty array against an empty table, integers against
//! floats, and numbers past what a Lua integer or a double holds exactly.
//! The conversion may change how it gets there and never what a script
//! reads.

use super::*;
use mlua::Lua;
use rb_schema::session::{RootAccess, WorkspaceRoot};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_schema::usage::Usage;
use serde_json::json;

/// The context of `event` as a handler's Lua table.
fn lua_ctx(lua: &Lua, event: HookEvent, ctx: &impl Serialize) -> mlua::Value {
    rb_lua::json::to_lua(lua, &context_json(event, ctx)).expect("a Lua value")
}

/// The context through JSON, as handlers were given it before it went
/// straight to Lua: the reference the direct conversion must match.
fn context_json(event: HookEvent, ctx: &impl Serialize) -> Value {
    let mut value = serde_json::to_value(ctx).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.insert("event".to_string(), Value::String(event.name().to_string()));
    }
    value
}

/// A Lua value written out with everything a script can tell apart: the
/// array marker (`[...]` against `{...}`), `rb.json.null`, the integer or
/// float kind of a number, and keys in a stable order.
fn view(lua: &Lua, value: mlua::Value) -> String {
    let show: mlua::Function = lua
        .load(
            r##"
            local null = ...
            local function show(v)
              if rawequal(v, null) then return "null" end
              local t = type(v)
              if t == "table" then
                -- Only the array marker gives a converted table a metatable.
                local array = getmetatable(v) ~= nil
                local keys = {}
                for k in pairs(v) do keys[#keys + 1] = k end
                table.sort(keys, function(a, b)
                  if type(a) ~= type(b) then return type(a) < type(b) end
                  return a < b
                end)
                local parts = {}
                for _, k in ipairs(keys) do
                  local name = type(k) == "number" and ("#" .. math.type(k) .. tostring(k)) or k
                  parts[#parts + 1] = name .. "=" .. show(v[k])
                end
                local open, close = "{", "}"
                if array then open, close = "[", "]" end
                return open .. table.concat(parts, ",") .. close
              elseif t == "number" then
                if math.type(v) == "integer" then return "int:" .. tostring(v) end
                return "float:" .. string.format("%.17g", v)
              elseif t == "string" then
                return string.format("%q", v)
              end
              return t .. ":" .. tostring(v)
            end
            return function(v) return show(v) end
            "##,
        )
        .call(rb_lua::json::null(lua))
        .expect("the viewer loads");
    show.call(value).expect("the viewer runs")
}

/// What a handler sees of `ctx`, which the direct conversion and the one
/// through JSON must agree on.
fn seen(event: HookEvent, ctx: &impl EventCtx) -> String {
    let lua = Lua::new();
    let direct = HookCtx::new(event, ctx).to_lua(&lua).expect("a Lua value");
    let direct = view(&lua, direct);
    let reference = lua_ctx(&lua, event, ctx);
    assert_eq!(direct, view(&lua, reference), "the two conversions differ");
    direct
}

fn call() -> ToolCallCtx {
    ToolCallCtx {
        session_id: "s".into(),
        turn_id: "t".into(),
        tool: "read_file".into(),
        tool_use_id: "c1".into(),
        input: json!({
            "path": "a.rs",
            "nothing": null,
            "list": [],
            "object": {},
            "holes": [1, null, 3],
            "int": 1,
            "whole_float": 1.0,
            "float": 0.5,
            "i64_min": i64::MIN,
            "i64_max": i64::MAX,
            "past_i64": u64::MAX,
            "past_double": 9007199254740993_u64,
        }),
        cwd: "/w".into(),
        agent: None,
        mode: "regular".into(),
        category: "read".into(),
        resources: vec![],
        command: None,
        mcp: None,
    }
}

#[test]
fn a_tool_result_keeps_nulls_empty_arrays_and_number_kinds() {
    let ctx = ToolResultCtx {
        call: call(),
        output: "out".into(),
        is_error: false,
        duration_ms: u64::MAX,
        truncated: false,
        modified_by: vec![],
    };
    assert_eq!(
        seen(HookEvent::ToolResult, &ctx),
        concat!(
            "{category=\"read\",cwd=\"/w\",duration_ms=float:1.8446744073709552e+19,",
            "event=\"tool.result\",",
            "input={float=float:0.5,holes=[#integer1=int:1,#integer2=null,#integer3=int:3],",
            "i64_max=int:9223372036854775807,i64_min=int:-9223372036854775808,int=int:1,",
            "list=[],nothing=null,object={},past_double=int:9007199254740993,",
            "past_i64=float:1.8446744073709552e+19,path=\"a.rs\",whole_float=float:1},",
            "is_error=boolean:false,mode=\"regular\",modified_by=[],output=\"out\",resources=[],",
            "session_id=\"s\",tool=\"read_file\",tool_use_id=\"c1\",truncated=boolean:false,turn_id=\"t\"}"
        )
    );
}

#[test]
fn a_tool_call_with_an_agent_and_a_command_has_those_keys() {
    let mut call = call();
    call.input = json!({});
    call.agent = Some("explore".into());
    call.command = Some(rb_schema::hook::ToolCommand {
        raw: "ls".into(),
        program: None,
        args: vec![],
        compound: false,
    });
    call.resources = vec![rb_schema::hook::ToolResource {
        kind: "path".into(),
        path: "/w/a".into(),
        access: "read".into(),
    }];
    let ctx = ToolRunCtx {
        call,
        approved: true,
    };
    assert_eq!(
        seen(HookEvent::ToolCall, &ctx),
        concat!(
            "{agent=\"explore\",approved=boolean:true,category=\"read\",",
            "command={args=[],compound=boolean:false,raw=\"ls\"},cwd=\"/w\",event=\"tool.call\",",
            "input={},mode=\"regular\",",
            "resources=[#integer1={access=\"read\",kind=\"path\",path=\"/w/a\"}],",
            "session_id=\"s\",tool=\"read_file\",tool_use_id=\"c1\",turn_id=\"t\"}"
        )
    );
}

#[test]
fn an_inject_context_has_null_for_an_unset_count_and_no_key_for_a_skipped_one() {
    let ctx = InjectCtx {
        session_id: "s".into(),
        turn_id: "t".into(),
        step: 2,
        reason: InjectReason::AfterTools,
        agent: None,
        mode: "plan".into(),
        provider: "p".into(),
        model: "m".into(),
        cwd: "/w".into(),
        date: "2026-11-06".into(),
        usage: Usage {
            input_tokens: 7,
            cache_read_tokens: Some(3),
            ..Usage::default()
        },
        context_tokens: 10,
        context_window: None,
        last_batch: vec![],
        turns_since_start: 1,
        roots: vec![WorkspaceRoot {
            path: "/r".into(),
            access: RootAccess::Read,
        }],
    };
    assert_eq!(
        seen(HookEvent::ContextInject, &ctx),
        concat!(
            "{context_tokens=int:10,cwd=\"/w\",date=\"2026-11-06\",event=\"context.inject\",",
            "last_batch=[],mode=\"plan\",model=\"m\",provider=\"p\",reason=\"after_tools\",",
            "roots=[#integer1={access=\"read\",path=\"/r\"}],session_id=\"s\",step=int:2,",
            "turn_id=\"t\",turns_since_start=int:1,",
            "usage={cache_creation_tokens=null,cache_read_tokens=int:3,input_tokens=int:7,",
            "output_tokens=int:0,reasoning_tokens=null}}"
        )
    );
}

#[test]
fn an_added_message_keeps_its_blocks_tags_and_optional_fields() {
    let ctx = MessageAddedCtx {
        session_id: "s".into(),
        index: 3,
        message: TranscriptMessage {
            id: "m".into(),
            role: Role::Tool,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    output: "out".into(),
                    is_error: false,
                    tool_name: Some("read_file".into()),
                    input: Some(json!({"path": "a"})),
                    display: Some(Value::Null),
                    modified_by: vec![],
                    cleared_at: None,
                    images: vec![],
                },
                ContentBlock::Thinking {
                    text: "hm".into(),
                    signature: None,
                    replay: None,
                },
            ],
            created_at: 1,
        },
    };
    assert_eq!(
        seen(HookEvent::MessageAdded, &ctx),
        concat!(
            "{event=\"message.added\",index=int:3,message={",
            "content=[#integer1={display=null,input={path=\"a\"},is_error=boolean:false,output=\"out\",",
            "tool_name=\"read_file\",tool_use_id=\"c1\",type=\"tool_result\"},",
            "#integer2={signature=null,text=\"hm\",type=\"thinking\"}],",
            "created_at=int:1,id=\"m\",role=\"Tool\"},session_id=\"s\"}"
        )
    );
}

#[test]
fn a_context_a_spec_fires_crosses_as_written() {
    let ctx = json!({
        "a": null,
        "b": [null],
        "c": [],
        "d": {},
        "e": [[], {}],
        "event": "not this",
    });
    assert_eq!(
        seen(HookEvent::TurnStart, &ctx),
        "{a=null,b=[#integer1=null],c=[],d={},e=[#integer1=[],#integer2={}],event=\"turn.start\"}"
    );
    // A context that is not an object gets no event name.
    assert_eq!(seen(HookEvent::TurnStart, &json!([1])), "[#integer1=int:1]");
    assert_eq!(seen(HookEvent::TurnStart, &Value::Null), "null");
}
