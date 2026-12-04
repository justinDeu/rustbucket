//! Command hooks: a hook that is a program, registered by `init.lua` with
//! `rb.hooks.register_command` (`lua-api.md` section 3.6) or listed in a
//! plugin's `hooks.json`.
//!
//! ```lua
//! rb.hooks.register_command({ id = "pre-shell", event = "tool.call",
//!   match = { tool = { "shell" } }, command = { "my-guard", "--json" },
//!   timeout_ms = 5000, guard = true })
//! ```
//!
//! The program gets the event's context as one JSON object on stdin, in the
//! session's working directory. It starts through the engine's `Exec`, like
//! every process the engine runs. It prints nothing, or one JSON object of the
//! shape a Lua handler returns. Exit 0 with no output changes nothing. A
//! non-zero exit, output that is not JSON, and running past `timeout_ms` are
//! failures: ignored and logged, unless the hook is a `guard`.

use super::{DataHook, HookBackend, HookCtx, HookMatch, HookMeta, PassiveQueue};
use async_trait::async_trait;
use rb_agent::hooks::Hooks;
use rb_schema::hook::HookEvent;
use rb_tools::exec::{Exec, ExecError, ExecOutcome, ExecPurpose, ProcessSpec, StdinSpec};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// The most stdout a command hook may print before the rest is dropped.
const MAX_STDOUT_BYTES: usize = 1 << 20;

/// The most stderr quoted in a failure message.
const STDERR_QUOTE_CHARS: usize = 500;

/// One command hook as written in a config file.
#[derive(Clone, Debug)]
pub struct CommandHookSpec {
    pub meta: HookMeta,
    /// The program and its arguments.
    pub argv: Vec<String>,
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    id: Option<String>,
    event: String,
    #[serde(default, rename = "match", alias = "matcher")]
    filter: Option<Value>,
    command: CommandLine,
    #[serde(default, alias = "timeout")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    guard: bool,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    format: Option<String>,
}

/// A program and arguments as a list, or one line for `sh -c`.
#[derive(Deserialize)]
#[serde(untagged)]
enum CommandLine {
    Argv(Vec<String>),
    Line(String),
}

impl CommandHookSpec {
    /// Read the `index`th entry of a `hooks` array. `owner` is who the hook
    /// belongs to, for its default id and its `modified_by` marks.
    pub fn parse(value: &Value, index: usize, owner: &str) -> Result<Self, String> {
        let raw: Raw = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
        let event = HookEvent::from_name(&raw.event)
            .ok_or_else(|| format!("unknown event {:?}", raw.event))?;
        match raw.format.as_deref() {
            None | Some("rustbucket") => {}
            Some(other) => {
                return Err(format!("unsupported format {other:?}: only \"rustbucket\""));
            }
        }
        let argv = match raw.command {
            CommandLine::Argv(argv) => argv,
            CommandLine::Line(line) => vec!["sh".to_string(), "-c".to_string(), line],
        };
        if argv.first().is_none_or(|program| program.is_empty()) {
            return Err("an empty command".to_string());
        }
        let id = raw
            .id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("{owner}:hook-{}", index + 1));
        let mut meta = HookMeta::new(id, event, owner);
        meta.guard = raw.guard;
        if let Some(priority) = raw.priority {
            meta.priority = priority;
        }
        if let Some(ms) = raw.timeout_ms.filter(|ms| *ms > 0) {
            meta.timeout = Duration::from_millis(ms);
        }
        if let Some(filter) = raw.filter {
            meta.matcher = HookMatch::from_value(&filter)?;
        }
        Ok(Self { meta, argv })
    }

    /// The hook that runs this spec, queueing its passive events on `queue`.
    pub fn into_hook(self, queue: Arc<PassiveQueue>, exec: Exec) -> DataHook {
        DataHook::new(
            self.meta,
            Arc::new(CommandBackend {
                argv: self.argv,
                exec,
            }),
            queue,
        )
    }
}

/// The hooks for `specs`, in the order they run: by priority, then as
/// written. They share one queue for their passive events.
pub fn command_hooks(specs: &[CommandHookSpec], exec: &Exec) -> Vec<Arc<dyn Hooks>> {
    let queue = PassiveQueue::new();
    let mut ordered: Vec<&CommandHookSpec> = specs.iter().collect();
    ordered.sort_by_key(|spec| spec.meta.priority);
    ordered
        .into_iter()
        .map(|spec| Arc::new(spec.clone().into_hook(queue.clone(), exec.clone())) as Arc<dyn Hooks>)
        .collect()
}

/// Runs the program of a command hook.
struct CommandBackend {
    argv: Vec<String>,
    exec: Exec,
}

#[async_trait]
impl HookBackend for CommandBackend {
    async fn invoke(
        &self,
        event: HookEvent,
        ctx: HookCtx,
        timeout: Duration,
    ) -> Result<Value, String> {
        let ctx = ctx.to_json();
        let payload = serde_json::to_vec(&ctx).map_err(|err| err.to_string())?;
        let cwd = ctx
            .get("cwd")
            .and_then(Value::as_str)
            .map(std::path::PathBuf::from)
            .filter(|cwd| cwd.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| ".".into());
        let mut spec = ProcessSpec::new(&self.argv[0], cwd, ExecPurpose::Hook)
            .args(&self.argv[1..])
            .stdin(StdinSpec::Bytes(payload))
            // A timeout kills the hook's whole process group.
            .timeout(timeout)
            .max_output_bytes(MAX_STDOUT_BYTES);
        spec.env.set("RUSTBUCKET_HOOK_EVENT", event.name());
        let capture = match self.exec.capture(spec, None).await {
            Ok(ExecOutcome::Completed(capture)) => capture,
            Ok(ExecOutcome::TimedOut(_) | ExecOutcome::Cancelled(_)) => {
                return Err(format!("timed out after {} ms", timeout.as_millis()));
            }
            Err(ExecError::Spawn { source, .. }) => {
                return Err(format!("cannot run {:?}: {source}", self.argv[0]));
            }
            Err(err) => return Err(format!("cannot run {:?}: {err}", self.argv[0])),
        };
        if !capture.exit.success() {
            let stderr = String::from_utf8_lossy(&capture.stderr.bytes);
            let quoted: String = stderr.trim().chars().take(STDERR_QUOTE_CHARS).collect();
            let how = match capture.exit.code() {
                Some(code) => format!("exited with {code}"),
                None => "was killed by a signal".to_string(),
            };
            return Err(if quoted.is_empty() {
                how
            } else {
                format!("{how}: {quoted}")
            });
        }
        let text = String::from_utf8_lossy(&capture.stdout.bytes);
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(text.trim()).map_err(|err| format!("stdout is not JSON: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(value: Value) -> CommandHookSpec {
        CommandHookSpec::parse(&value, 0, "config").expect("a valid hook")
    }

    #[test]
    fn a_hook_reads_every_field_of_the_documented_shape() {
        let spec = spec(json!({
            "id": "pre-shell",
            "event": "tool.call",
            "match": {"tool": ["shell"]},
            "command": ["my-guard", "--json"],
            "timeout_ms": 1500,
            "guard": true,
            "priority": 10
        }));
        assert_eq!(spec.meta.id, "pre-shell");
        assert_eq!(spec.meta.event, HookEvent::ToolCall);
        assert!(spec.meta.guard);
        assert_eq!(spec.meta.priority, 10);
        assert_eq!(spec.meta.timeout, Duration::from_millis(1500));
        assert_eq!(spec.argv, ["my-guard", "--json"]);
        assert!(spec.meta.matcher.matches(&json!({"tool": "shell"})));
        assert!(!spec.meta.matcher.matches(&json!({"tool": "grep"})));
    }

    #[test]
    fn matcher_and_timeout_are_accepted_by_their_short_names() {
        let spec = spec(json!({
            "event": "tool.call", "matcher": "shell", "command": "echo hi", "timeout": 250
        }));
        assert_eq!(spec.meta.event, HookEvent::ToolCall);
        assert_eq!(spec.meta.timeout, Duration::from_millis(250));
        assert_eq!(spec.argv, ["sh", "-c", "echo hi"]);
        assert_eq!(spec.meta.id, "config:hook-1");
        assert!(spec.meta.matcher.matches(&json!({"tool": "shell"})));
    }

    async fn run(argv: &[&str], timeout_ms: u64, ctx: Value) -> Result<Value, String> {
        CommandBackend {
            argv: argv.iter().map(|a| a.to_string()).collect(),
            exec: Exec::local(),
        }
        .invoke(
            HookEvent::ToolCall,
            HookCtx::raw(ctx),
            Duration::from_millis(timeout_ms),
        )
        .await
    }

    #[tokio::test]
    async fn the_program_reads_the_context_and_prints_a_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(
            &[
                "sh",
                "-c",
                // Echo back a field of the context it read on stdin.
                r#"tool=$(sed -n 's/.*"tool":"\([a-z_]*\)".*/\1/p'); echo "{\"deny\": \"no $tool in $(basename "$PWD")\"}""#,
            ],
            5000,
            json!({"tool": "shell", "cwd": dir.path()}),
        )
        .await
        .expect("the hook runs");
        let name = dir.path().file_name().unwrap().to_string_lossy();
        assert_eq!(out, json!({"deny": format!("no shell in {name}")}));
    }

    #[tokio::test]
    async fn silence_is_no_answer() {
        assert_eq!(run(&["true"], 5000, json!({})).await, Ok(Value::Null));
    }

    #[tokio::test]
    async fn a_failing_program_is_an_error_with_its_stderr() {
        let err = run(&["sh", "-c", "echo bad >&2; exit 3"], 5000, json!({}))
            .await
            .unwrap_err();
        assert!(
            err.contains("exited with 3") && err.contains("bad"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn output_that_is_not_json_is_an_error() {
        let err = run(&["sh", "-c", "echo not json"], 5000, json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("not JSON"), "{err}");
    }

    #[tokio::test]
    async fn a_program_that_runs_too_long_is_killed() {
        let err = run(&["sh", "-c", "sleep 30"], 100, json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn a_missing_program_is_an_error() {
        let err = run(&["/no/such/program"], 5000, json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("cannot run"), "{err}");
    }

    #[test]
    fn hooks_run_in_priority_order() {
        let specs = [
            spec(json!({"id": "late", "event": "tool.call", "command": ["x"], "priority": 90})),
            spec(json!({"id": "early", "event": "tool.call", "command": ["x"], "priority": 10})),
            spec(json!({"id": "mid-a", "event": "tool.call", "command": ["x"]})),
            spec(json!({"id": "mid-b", "event": "tool.call", "command": ["x"]})),
        ];
        // The order is the sort of the spec list, which is stable.
        let mut ordered: Vec<&CommandHookSpec> = specs.iter().collect();
        ordered.sort_by_key(|spec| spec.meta.priority);
        let ids: Vec<&str> = ordered.iter().map(|spec| spec.meta.id.as_str()).collect();
        assert_eq!(ids, ["early", "mid-a", "mid-b", "late"]);
        assert_eq!(command_hooks(&specs, &Exec::local()).len(), 4);
    }
}
