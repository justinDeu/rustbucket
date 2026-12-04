//! The layout-measure sandbox and its memo.
//!
//! [`UiLuaHost::call_layout_measure`](super::UiLuaHost::call_layout_measure)
//! sits on the frame path: the input panel of the default layout is sized by
//! a measure, so a draw with changed inputs runs one and a draw without
//! answers from the memo. One sandbox VM serves one measure source, with the
//! source compiled once, and every call runs it in a fresh environment.
//!
//! The isolation is what it was when every call built a fresh VM: the
//! sandbox reaches no host API, no filesystem and nothing of the session,
//! and nothing a call writes survives it. The per-call environment is an
//! empty table whose `__index` is a copy of the frozen stdlib snapshot
//! (`_G` dropped, `dofile`/`loadfile`/`load`/`collectgarbage`/`print`
//! removed, the string metatable protected), so a global write or a library
//! write dies with the call that made it.

use super::*;
use std::collections::HashMap;

/// Live sandbox VMs at most; past that the map resets. A UI carries a
/// measure per measured panel, so a handful covers every layout it drew.
const MAX_SANDBOXES: usize = 8;
/// Sources the memo holds at most, and widths per source.
const MAX_MEMO_SOURCES: usize = MAX_SANDBOXES;
const MAX_MEMO_WIDTHS: usize = 8;
/// The memory ceiling of one sandbox, unchanged from the per-call VM.
const MEMORY_LIMIT: usize = 32 * 1024 * 1024;

/// Builds a call's environment: a fresh, empty `_ENV` table whose `__index`
/// is a copy of the frozen stdlib snapshot. The copy is per call — a library
/// write (`math.cache = 1`) dies with the call like any other global write —
/// and the metatable is protected, so a measure cannot reach or replace what
/// it inherits.
const ENV_BUILDER: &str = r#"
return function(template)
    local safe = {}
    for k, v in pairs(template) do
        if type(v) == 'table' then
            local copy = {}
            for fk, fv in pairs(v) do copy[fk] = fv end
            safe[k] = copy
        else
            safe[k] = v
        end
    end
    return setmetatable({}, { __index = safe, __metatable = false })
end
"#;

/// One sandbox VM, measuring one source.
struct MeasureSandbox {
    lua: Lua,
    /// The compiled `return <source>` chunk, never executed as it is. Its
    /// `_ENV` upvalue is rebound to a fresh table before every call, so the
    /// source expression is evaluated inside that call's environment and the
    /// measure it returns captures nothing else.
    chunk: mlua::Function,
    /// The frozen stdlib snapshot the per-call environment is copied from.
    template: Table,
    /// `ENV_BUILDER`, compiled once.
    env_builder: mlua::Function,
}

impl MeasureSandbox {
    fn build(source: &str) -> Result<Self> {
        let lua = Lua::new_with(
            mlua::StdLib::MATH | mlua::StdLib::STRING | mlua::StdLib::TABLE,
            mlua::LuaOptions::default(),
        )?;
        lua.set_memory_limit(MEMORY_LIMIT)?;
        for name in ["dofile", "loadfile", "load", "collectgarbage", "print"] {
            lua.globals().set(name, Value::Nil)?;
        }
        // The frozen stdlib snapshot: the sandbox globals without `_G`, the
        // one table that leads back to the VM, and with the string metatable
        // protected — the last shared mutable table a string method call
        // could otherwise reach.
        let template: Table = lua
            .load(
                "getmetatable('').__metatable = false
                 local safe = {}
                 for k, v in pairs(_G) do
                     if k ~= '_G' then safe[k] = v end
                 end
                 return safe",
            )
            .eval()?;
        let env_builder = lua.load(ENV_BUILDER).eval()?;
        let chunk = lua.load(format!("return {source}")).into_function()?;
        Ok(Self {
            lua,
            chunk,
            template,
            env_builder,
        })
    }

    /// Measure once, in a fresh environment, under the deadline.
    fn run(&self, state: Value, width: u16, deadline: Instant) -> Result<u16> {
        let value = with_deadline(&self.lua, deadline, || {
            let env: Table = self.env_builder.call(self.template.clone())?;
            if !self.chunk.set_environment(env)? {
                return Err(mlua::Error::RuntimeError(
                    "measure source binds no environment".into(),
                ));
            }
            let measure: mlua::Function = self.chunk.call(())?;
            measure.call::<Value>((state, width))
        })?;
        if Instant::now() >= deadline {
            return Err(anyhow!("layout measurement exceeded deadline"));
        }
        match value {
            Value::Integer(rows) if rows >= 0 => Ok(rows.min(u16::MAX as i64) as u16),
            _ => Err(anyhow!("layout measure must return a non-negative integer")),
        }
    }
}

enum SandboxSlot {
    Live(MeasureSandbox),
    /// The source does not compile. Every later call answers with the same
    /// error instead of building a VM for it again.
    Broken(String),
}

/// One memo entry: the state the rows were measured under.
struct MemoEntry {
    state: serde_json::Value,
    rows: u16,
}

/// The measures of one host: a sandbox VM per source, and the memo of the
/// last result per source, width and state (constant-size, compared as a
/// whole). Both live in the host, so a UI reload, which builds a new host,
/// starts them empty.
#[derive(Default)]
pub(super) struct MeasureCache {
    sandboxes: HashMap<String, SandboxSlot>,
    memo: HashMap<String, HashMap<u16, MemoEntry>>,
    builds: u64,
    runs: u64,
}

impl MeasureCache {
    /// The rows of `source` at `width` under `state`: from the memo when the
    /// state is unchanged, else measured in the source's sandbox.
    pub(super) fn measure(
        &mut self,
        source: &str,
        state: serde_json::Value,
        width: u16,
        deadline: Instant,
    ) -> Result<u16> {
        if let Some(entry) = self.memo.get(source).and_then(|widths| widths.get(&width))
            && entry.state == state
        {
            return Ok(entry.rows);
        }
        let rows = self.run(source, &state, width, deadline)?;
        let widths = self.memo.entry(source.to_string()).or_default();
        if widths.len() >= MAX_MEMO_WIDTHS {
            widths.clear();
        }
        widths.insert(width, MemoEntry { state, rows });
        if self.memo.len() > MAX_MEMO_SOURCES {
            self.memo.clear();
        }
        Ok(rows)
    }

    /// Run the measure for real, past the memo.
    fn run(
        &mut self,
        source: &str,
        state: &serde_json::Value,
        width: u16,
        deadline: Instant,
    ) -> Result<u16> {
        self.runs += 1;
        let sandbox = self.sandbox(source)?;
        let state = json_to_lua_value(&sandbox.lua, state)?;
        if Instant::now() >= deadline {
            return Err(anyhow!("layout measurement preparation exceeded deadline"));
        }
        sandbox.run(state, width, deadline)
    }

    /// The source's sandbox, built (and kept) on first use.
    fn sandbox(&mut self, source: &str) -> Result<&MeasureSandbox> {
        if !self.sandboxes.contains_key(source) {
            let slot = match MeasureSandbox::build(source) {
                Ok(sandbox) => {
                    if self.sandboxes.len() >= MAX_SANDBOXES {
                        self.sandboxes.clear();
                    }
                    self.builds += 1;
                    SandboxSlot::Live(sandbox)
                }
                Err(error) => SandboxSlot::Broken(error.to_string()),
            };
            self.sandboxes.insert(source.to_string(), slot);
        }
        match self.sandboxes.get(source) {
            Some(SandboxSlot::Live(sandbox)) => Ok(sandbox),
            Some(SandboxSlot::Broken(message)) => Err(anyhow!(message.clone())),
            None => unreachable!("a slot was just inserted"),
        }
    }

    /// A test hook: how many sandbox VMs were built, and how many measures
    /// left the memo to run in one. Unchanged inputs move neither.
    #[cfg(test)]
    pub(super) fn invocations(&self) -> (u64, u64) {
        (self.builds, self.runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn measure(host: &UiLuaHost, source: &str, snapshot: &TuiSnapshot, width: u16) -> Result<u16> {
        host.call_layout_measure(
            source,
            snapshot,
            width,
            1,
            2,
            Instant::now() + Duration::from_secs(1),
        )
    }

    #[test]
    fn unchanged_inputs_answer_from_the_memo() {
        let host = UiLuaHost::new().unwrap();
        let snapshot = TuiSnapshot::default();
        let source = "function(s, w) return w + s.input.visual_rows end";
        assert_eq!(measure(&host, source, &snapshot, 80).unwrap(), 81);
        assert_eq!(host.measure_invocations(), (1, 1));
        assert_eq!(measure(&host, source, &snapshot, 80).unwrap(), 81);
        assert_eq!(host.measure_invocations(), (1, 1), "the memo answered");
    }

    #[test]
    fn changed_width_or_state_misses_the_memo() {
        let host = UiLuaHost::new().unwrap();
        let mut snapshot = TuiSnapshot::default();
        let source = "function(s, w) return s.conversation_empty and 1000 or w end";
        assert_eq!(measure(&host, source, &snapshot, 80).unwrap(), 1000);
        assert_eq!(measure(&host, source, &snapshot, 90).unwrap(), 1000);
        snapshot.transcript.streaming.waiting = true;
        assert_eq!(measure(&host, source, &snapshot, 80).unwrap(), 80);
        assert_eq!(
            host.measure_invocations(),
            (1, 3),
            "one sandbox serves every width; every change runs"
        );
        // All three are memoized now: repeats move nothing.
        assert_eq!(measure(&host, source, &snapshot, 80).unwrap(), 80);
        snapshot.transcript.streaming.waiting = false;
        assert_eq!(measure(&host, source, &snapshot, 90).unwrap(), 1000);
        assert_eq!(host.measure_invocations(), (1, 3));
    }

    #[test]
    fn a_call_writes_nothing_the_next_call_sees() {
        let host = UiLuaHost::new().unwrap();
        let snapshot = TuiSnapshot::default();
        let source = "function(s, w)
            counter = (counter or 0) + 1
            math.cache = (math.cache or 0) + 1
            string.cache = (string.cache or 0) + 1
            _ENV.extra = (_ENV.extra or 0) + 1
            return counter + math.cache + string.cache + _ENV.extra
        end";
        // Different widths force real runs; each must start from scratch.
        for width in [80u16, 81, 82] {
            assert_eq!(
                measure(&host, source, &snapshot, width).unwrap(),
                4,
                "width {width}"
            );
        }
        // The stdlib is whole after it: the library tables, and string
        // method dispatch through the protected metatable.
        assert_eq!(
            measure(
                &host,
                "function() return #('ab'):upper() + #string.rep('x', 3) end",
                &snapshot,
                80,
            )
            .unwrap(),
            5
        );
        // The environment inherits only the frozen snapshot: no `_G`, no
        // reachable metatable.
        assert_eq!(
            measure(
                &host,
                "function()
                    return (_G == nil) and (getmetatable(_ENV) == false)
                        and (getmetatable('') == false) and 1 or 0
                end",
                &snapshot,
                80,
            )
            .unwrap(),
            1
        );
    }

    #[test]
    fn deadline_and_memory_limit_still_bind_the_sandbox() {
        let host = UiLuaHost::new().unwrap();
        let snapshot = TuiSnapshot::default();
        // A deadline already past refuses before anything runs.
        assert!(
            host.call_layout_measure(
                "function() return 1 end",
                &snapshot,
                80,
                1,
                2,
                Instant::now(),
            )
            .is_err()
        );
        assert_eq!(host.measure_invocations(), (0, 0));
        // A measure that never returns is cut off by the deadline hook.
        let error = host
            .call_layout_measure(
                "function() while true do end end",
                &snapshot,
                80,
                1,
                2,
                Instant::now() + Duration::from_millis(200),
            )
            .unwrap_err();
        assert!(error.to_string().contains("budget"), "{error}");
        // The memory ceiling still applies, and the sandbox works after it.
        let hog = "function(s, w) local t = string.rep('x', 64 * 1024 * 1024) return #t end";
        assert!(measure(&host, hog, &snapshot, 80).is_err());
        assert_eq!(
            measure(&host, "function(s, w) return w end", &snapshot, 80).unwrap(),
            80
        );
    }

    #[test]
    fn a_broken_source_answers_its_error_without_another_vm() {
        let host = UiLuaHost::new().unwrap();
        let snapshot = TuiSnapshot::default();
        let source = "function(s, w) return ( end";
        assert!(measure(&host, source, &snapshot, 80).is_err());
        assert_eq!(host.measure_invocations(), (0, 1));
        assert!(measure(&host, source, &snapshot, 81).is_err());
        assert_eq!(
            host.measure_invocations(),
            (0, 2),
            "no sandbox VM was built for a source that does not compile"
        );
    }
}
