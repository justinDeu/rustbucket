//! The spec runner both hosts' test APIs stand on (plugins 13, lua-api 20.1).
//!
//! A [`SpecVm`] is a VM of its own for one spec file: a plain VM with the
//! standard libraries, an actor, and the globals `describe`, `it`,
//! `before_each`, `after_each`, `pending` and `assert`. The test API of the
//! host (`rb.test.*`) is installed by the host on the same VM before the file
//! runs. The plugin under test never runs here: it loads in the engine
//! session or the UI the spec builds.
//!
//! Loading a file runs it once, which registers its tests. Each test then
//! runs as one callback of the actor, so a test body may call the waiting
//! functions the host installed.

use crate::actor::{Actor, ActorLink, ActorOptions, CallError, Callback};
use crate::attribution::{Owner, Root};
use crate::{Vm, VmOptions};
use mlua::{Function, Lua, ObjectLike, StdLib, Table};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const RUNNER: &str = include_str!("spec_runner.lua");

/// The CPU a test body may run between two waits.
const BODY_BUDGET: Duration = Duration::from_secs(10);
/// The CPU a spec file may take to register its tests.
const LOAD_BUDGET: Duration = Duration::from_secs(10);
/// The wall time of one test.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// One test a spec file registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Case {
    /// Its position in the file, for [`SpecVm::run`].
    pub index: usize,
    /// The `describe` names and the `it` name, joined by spaces.
    pub name: String,
    /// Registered with `pending`: it does not run.
    pub pending: bool,
}

/// Why a test failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The line of the spec file the failure names, when the message does.
    pub line: Option<u32>,
    /// The message without the `file:line:` prefix.
    pub message: String,
}

/// A VM that runs the tests of one spec file.
pub struct SpecVm {
    vm: Vm,
    actor: Actor,
    api: Table,
    /// The chunk name of the file, `@<name>`.
    chunk: Option<String>,
    /// The CPU a test body may use between two waits.
    budget: Duration,
}

impl SpecVm {
    pub fn new() -> mlua::Result<Self> {
        let vm = Vm::new(VmOptions {
            // The specs get everything but `debug`: they are the repository's
            // own code or a plugin author's.
            stdlib: crate::StdlibSet(StdLib::ALL_SAFE),
            ..VmOptions::default()
        })?;
        let lua = vm.lua().clone();
        crate::base::install(&lua)?;
        let actor = Actor::new(
            &lua,
            ActorOptions {
                name: "rb-spec-vm".to_string(),
                ..ActorOptions::default()
            },
        )?;
        let globals = lua.globals();
        let api: Table = lua
            .load(RUNNER)
            .set_name("=spec runner")
            .call::<Table>(globals)?;
        Ok(Self {
            vm,
            actor,
            api,
            chunk: None,
            budget: BODY_BUDGET,
        })
    }

    /// Change the CPU a test body may use between two waits.
    pub fn set_body_budget(&mut self, budget: Duration) {
        self.budget = budget;
    }

    pub fn lua(&self) -> &Lua {
        self.vm.lua()
    }

    /// The `rb` table of this VM, where the host installs `rb.test`.
    pub fn rb(&self) -> mlua::Result<Table> {
        self.vm.rb()
    }

    pub fn link(&self) -> ActorLink {
        self.actor.link()
    }

    /// `function` as a spec calls it: an error that is a string gets the
    /// position of the spec line that called it, so a failure of a host call
    /// names a file and a line like an assertion does.
    pub fn guarded(&self, function: Function) -> mlua::Result<Function> {
        self.api.call_function("guard", function)
    }

    /// Run the spec file `source` and return the tests it registered. `name`
    /// is the chunk name, which failures show: a file name, not a long path. An error here is the file's: a syntax error, or
    /// a failure while it registered its tests.
    pub fn load(&mut self, name: &str, source: &str) -> Result<Vec<Case>, String> {
        let chunk = format!("@{name}");
        self.vm
            .run_chunk(&chunk, source, LOAD_BUDGET)
            .map_err(|e| strip_chunk(&e.to_string()))?;
        self.chunk = Some(chunk);
        let count: usize = self
            .api
            .call_function("count", ())
            .map_err(|e| e.to_string())?;
        let mut cases = Vec::with_capacity(count);
        for index in 1..=count {
            let (name, pending): (String, bool) = self
                .api
                .call_function("info", index)
                .map_err(|e| e.to_string())?;
            cases.push(Case {
                index,
                name,
                pending,
            });
        }
        Ok(cases)
    }

    /// Run one test. `Ok` when it passed.
    pub async fn run(&self, case: &Case) -> Result<(), Failure> {
        let api = self.api.clone();
        let index = case.index;
        let spec = Callback {
            label: format!("spec {}", case.name),
            root: Root::new(Owner::User, "spec"),
            session: None,
            budget: self.budget,
            exceeded: "the spec ran too long without waiting",
            user_started: false,
        };
        let outcome = self
            .actor
            .link()
            .call(
                spec,
                CancellationToken::new(),
                TEST_TIMEOUT,
                move |_| {
                    let run: Function = api.get("run")?;
                    Ok((
                        run,
                        mlua::MultiValue::from_vec(vec![mlua::Value::Integer(index as _)]),
                    ))
                },
                |_, values| {
                    let mut values = values.into_iter();
                    let ok = matches!(values.next(), Some(mlua::Value::Boolean(true)));
                    let message = match values.next() {
                        Some(mlua::Value::String(text)) => text.to_string_lossy().to_string(),
                        _ => String::new(),
                    };
                    Ok((ok, message))
                },
            )
            .await;
        match outcome {
            Ok((true, _)) => Ok(()),
            Ok((false, message)) => Err(self.failure(&message)),
            Err(CallError::Timeout(after)) => Err(Failure {
                line: None,
                message: format!("the test did not finish in {} s", after.as_secs()),
            }),
            Err(error) => Err(Failure {
                line: None,
                message: error.to_string(),
            }),
        }
    }

    /// Split a message into the line of the spec file and the text.
    fn failure(&self, message: &str) -> Failure {
        let located = self
            .chunk
            .as_deref()
            .and_then(|c| c.strip_prefix('@'))
            .and_then(|name| split_position(name, message));
        match located {
            Some((line, text)) => Failure {
                line: Some(line),
                message: text.to_string(),
            },
            None => Failure {
                line: None,
                message: message.to_string(),
            },
        }
    }
}

/// Split `<name>:<line>: <text>` of a Lua error. Lua shortens a chunk name of
/// 60 characters or more to `...<tail>` in a position, so the prefix is the
/// name, or `...` and the end of the name.
fn split_position<'a>(name: &str, message: &'a str) -> Option<(u32, &'a str)> {
    let rest = match message.strip_prefix("...") {
        Some(shortened) => {
            let at = shortened
                .match_indices(':')
                .map(|(at, _)| at)
                .find(|&at| at > 0 && name.ends_with(&shortened[..at]))?;
            &shortened[at + 1..]
        }
        None => message.strip_prefix(name)?.strip_prefix(':')?,
    };
    let (digits, text) = rest.split_once(": ")?;
    Some((digits.parse().ok()?, text))
}

/// An error from the file, without mlua's `runtime error: ` frame.
fn strip_chunk(message: &str) -> String {
    message
        .strip_prefix("runtime error: ")
        .unwrap_or(message)
        .lines()
        .next()
        .unwrap_or(message)
        .to_string()
}

/// How one test ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(Failure),
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseReport {
    pub name: String,
    pub outcome: Outcome,
}

/// What one spec file did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileReport {
    /// The path as shown to the user.
    pub file: String,
    /// The file did not load, or its setup failed: none of its tests ran.
    pub error: Option<String>,
    pub cases: Vec<CaseReport>,
}

/// What a run of a plugin's specs did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub files: Vec<FileReport>,
}

impl Report {
    pub fn passed(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Passed))
    }

    pub fn pending(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Pending))
    }

    /// Tests that failed, and files that did not load.
    pub fn failed(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Failed(_)))
            + self.files.iter().filter(|f| f.error.is_some()).count()
    }

    fn count(&self, pick: impl Fn(&Outcome) -> bool) -> usize {
        self.files
            .iter()
            .flat_map(|f| &f.cases)
            .filter(|c| pick(&c.outcome))
            .count()
    }

    /// Whether every test passed or is pending and every file loaded.
    pub fn ok(&self) -> bool {
        self.failed() == 0
    }

    /// One line per failure: file, line, test and message.
    pub fn failure_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for file in &self.files {
            if let Some(error) = &file.error {
                lines.push(format!("{}: {}", file.file, one_line(error)));
            }
            for case in &file.cases {
                if let Outcome::Failed(failure) = &case.outcome {
                    let at = match failure.line {
                        Some(line) => format!("{}:{line}", file.file),
                        None => file.file.clone(),
                    };
                    lines.push(format!(
                        "{at}: {}: {}",
                        case.name,
                        one_line(&failure.message)
                    ));
                }
            }
        }
        lines
    }

    /// `3 passed, 1 failed, 2 pending`.
    pub fn summary(&self) -> String {
        format!(
            "{} passed, {} failed, {} pending",
            self.passed(),
            self.failed(),
            self.pending()
        )
    }

    /// The report as one JSON document.
    pub fn json(&self) -> serde_json::Value {
        use serde_json::json;
        json!({
            "passed": self.passed(),
            "failed": self.failed(),
            "pending": self.pending(),
            "files": self.files.iter().map(|file| json!({
                "file": file.file,
                "error": file.error,
                "tests": file.cases.iter().map(|case| match &case.outcome {
                    Outcome::Passed => json!({ "name": case.name, "status": "passed" }),
                    Outcome::Pending => json!({ "name": case.name, "status": "pending" }),
                    Outcome::Failed(failure) => json!({
                        "name": case.name,
                        "status": "failed",
                        "line": failure.line,
                        "message": failure.message,
                    }),
                }).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })
    }
}

fn one_line(text: &str) -> String {
    text.lines().map(str::trim).collect::<Vec<_>>().join(" / ")
}

/// What a host does around the tests of one file.
pub trait SpecHost: Send + Sync {
    /// After each test: close what it opened and forget what it set up.
    fn after_case(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
}

/// The host of a file with no test API of its own.
pub struct NoHost;

impl SpecHost for NoHost {
    fn after_case(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// The spec files of a plugin's `tests/`, by name: the UI specs
/// (`*_ui_spec.lua`) when `ui` is set, the others when not.
pub fn spec_files(plugin_dir: &std::path::Path, ui: bool) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(plugin_dir.join("tests")) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            path.is_file() && name.ends_with("_spec.lua") && name.ends_with("_ui_spec.lua") == ui
        })
        .collect();
    files.sort();
    files
}

/// Run one spec file on a VM of its own. `setup` installs the host's test API
/// and returns the host that cleans up after each test. A test is skipped
/// unless `filter` is in its file's name or its own.
pub async fn run_file<H: SpecHost>(
    path: &std::path::Path,
    display: &str,
    filter: Option<&str>,
    setup: impl FnOnce(&SpecVm) -> mlua::Result<H>,
) -> FileReport {
    let fail = |error: String| FileReport {
        file: display.to_string(),
        error: Some(error),
        cases: Vec::new(),
    };
    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(e) => return fail(format!("cannot read the file: {e}")),
    };
    let mut vm = match SpecVm::new() {
        Ok(vm) => vm,
        Err(e) => return fail(format!("cannot start the spec VM: {e}")),
    };
    let host = match setup(&vm) {
        Ok(host) => host,
        Err(e) => return fail(format!("cannot install the test API: {e}")),
    };
    // The file name, not the path: Lua shortens a long chunk name in
    // positions, and a plugin directory is often deep.
    let name = path
        .file_name()
        .map_or_else(|| display.to_string(), |n| n.to_string_lossy().to_string());
    let cases = match vm.load(&name, &source) {
        Ok(cases) => cases,
        Err(e) => return fail(e),
    };
    // The directory is no part of the match: a filter `plan` must not keep
    // every test of a plugin that lives under `~/planner`.
    let file_matches = filter.is_none_or(|f| name.contains(f));
    let mut report = FileReport {
        file: display.to_string(),
        error: None,
        cases: Vec::new(),
    };
    for case in cases {
        if !file_matches && !filter.is_none_or(|f| case.name.contains(f)) {
            continue;
        }
        let outcome = if case.pending {
            Outcome::Pending
        } else {
            let outcome = match vm.run(&case).await {
                Ok(()) => Outcome::Passed,
                Err(failure) => Outcome::Failed(failure),
            };
            host.after_case().await;
            outcome
        };
        report.cases.push(CaseReport {
            name: case.name,
            outcome,
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(source: &str) -> (SpecVm, Vec<Case>) {
        let mut vm = SpecVm::new().unwrap();
        let cases = vm.load("/specs/x_spec.lua", source).unwrap();
        (vm, cases)
    }

    async fn run_all(vm: &SpecVm, cases: &[Case]) -> Vec<Result<(), Failure>> {
        let mut out = Vec::new();
        for case in cases {
            out.push(vm.run(case).await);
        }
        out
    }

    #[test]
    fn describe_nests_names_and_pending_does_not_run() {
        let (_, cases) = load(
            r#"
            describe("a", function()
              describe("b", function()
                it("one", function() end)
              end)
              pending("two")
            end)
            it("top", function() end)
            "#,
        );
        let names: Vec<(&str, bool)> = cases.iter().map(|c| (c.name.as_str(), c.pending)).collect();
        assert_eq!(names, [("a b one", false), ("a two", true), ("top", false)]);
    }

    #[tokio::test]
    async fn assertions_pass_and_fail_with_the_line_of_the_spec() {
        let (vm, cases) = load(
            r#"
            it("passes", function()
              assert.equal(1, 1)
              assert.same({ a = { 1, 2 } }, { a = { 1, 2 } })
              assert.truthy("x")
              assert.falsy(nil)
              assert.matches("hello", "^he")
              assert.errors(function() error("boom") end, "boom")
              assert(true)
            end)
            it("fails equal", function()
              assert.equal(1, 2)
            end)
            it("fails same", function()
              assert.same({ 1 }, { 2 })
            end)
            it("fails errors", function()
              assert.errors(function() end)
            end)
            it("fails with a message", function()
              assert.truthy(false, "the flag")
            end)
            it("plain assert", function()
              assert(false, "plain")
            end)
            "#,
        );
        let results = run_all(&vm, &cases).await;
        assert_eq!(results[0], Ok(()));
        let fail = |i: usize| results[i].clone().unwrap_err();
        assert_eq!(fail(1).line, Some(12));
        assert_eq!(fail(1).message, "expected 2, got 1");
        assert_eq!(fail(2).line, Some(15));
        assert_eq!(fail(2).message, "expected { 2 }, got { 1 }");
        assert_eq!(fail(3).line, Some(18));
        assert!(fail(3).message.contains("raise an error"));
        assert_eq!(fail(4).line, Some(21));
        assert_eq!(
            fail(4).message,
            "the flag: expected a truthy value, got false"
        );
        assert_eq!(fail(5).line, Some(24));
        assert_eq!(fail(5).message, "plain");
    }

    #[tokio::test]
    async fn hooks_wrap_each_test_outside_in_and_after_hooks_run_after_a_failure() {
        let (vm, cases) = load(
            r#"
            log = {}
            describe("outer", function()
              before_each(function() log[#log + 1] = "outer before" end)
              after_each(function() log[#log + 1] = "outer after" end)
              describe("inner", function()
                before_each(function() log[#log + 1] = "inner before" end)
                after_each(function() log[#log + 1] = "inner after" end)
                it("fails", function()
                  log[#log + 1] = "body"
                  error("nope", 0)
                end)
              end)
            end)
            it("reads the log", function()
              assert.same(log, {
                "outer before", "inner before", "body", "inner after", "outer after",
              })
            end)
            "#,
        );
        let results = run_all(&vm, &cases).await;
        assert_eq!(results[0].clone().unwrap_err().message, "nope");
        assert_eq!(results[1], Ok(()));
    }

    #[test]
    fn a_syntax_error_is_the_files_and_names_its_line() {
        let mut vm = SpecVm::new().unwrap();
        let err = vm
            .load("/specs/x_spec.lua", "it('x', function()\n  local = 1\nend)")
            .unwrap_err();
        assert!(err.contains("x_spec.lua:2"), "{err}");
    }

    #[tokio::test]
    async fn a_body_may_wait() {
        let mut vm = SpecVm::new().unwrap();
        let lua = vm.lua().clone();
        let sleep = crate::actor::waiting_function(&lua, "sleep", |_, ms: u64| {
            Ok(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok::<_, String>(ms)
            })
        })
        .unwrap();
        lua.globals().set("sleep", sleep).unwrap();
        let cases = vm
            .load(
                "/specs/x_spec.lua",
                "it('waits', function() assert.equal(sleep(5), 5) end)",
            )
            .unwrap();
        assert_eq!(vm.run(&cases[0]).await, Ok(()));
    }

    #[tokio::test]
    async fn a_runaway_body_is_cut_off_and_the_next_test_still_runs() {
        let (mut vm, cases) = load(
            r#"
            it("spins", function() while true do end end)
            it("fine", function() end)
            "#,
        );
        vm.set_body_budget(Duration::from_millis(100));
        // The CPU deadline raises a Lua error, which fails the test.
        let first = vm.run(&cases[0]).await.unwrap_err();
        assert!(first.message.contains("too long"), "{first:?}");
        assert_eq!(vm.run(&cases[1]).await, Ok(()));
    }

    #[tokio::test]
    async fn a_failure_keeps_its_line_when_lua_shortens_a_long_chunk_name() {
        // Lua shows a chunk name of 60 characters or more as `...<tail>`.
        let name = format!("{}_spec.lua", "a".repeat(70));
        let mut vm = SpecVm::new().unwrap();
        let cases = vm
            .load(&name, "it('x', function()\n  assert.equal(1, 2)\nend)")
            .unwrap();
        let failure = vm.run(&cases[0]).await.unwrap_err();
        assert_eq!(failure.line, Some(2), "{failure:?}");
        assert_eq!(failure.message, "expected 2, got 1");
    }

    #[test]
    fn split_position_reads_a_whole_and_a_shortened_name() {
        assert_eq!(
            split_position("x_spec.lua", "x_spec.lua:7: boom: twice"),
            Some((7, "boom: twice"))
        );
        assert_eq!(
            split_position("some_long_name_spec.lua", "...long_name_spec.lua:7: boom"),
            Some((7, "boom"))
        );
        // A tail that is not the end of the name is another file's error.
        assert_eq!(split_position("x_spec.lua", "...other.lua:7: boom"), None);
        assert_eq!(split_position("x_spec.lua", "other.lua:7: boom"), None);
        assert_eq!(split_position("x_spec.lua", "x_spec.lua:seven: boom"), None);
    }

    #[tokio::test]
    async fn a_filter_matches_the_file_name_and_the_test_not_the_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("planner-plugin").join("tests");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("modes_spec.lua");
        std::fs::write(
            &file,
            "it('lists the modes', function() end)\nit('plan exactly', function() end)",
        )
        .unwrap();
        // The display path holds the directory, as the runner shows it.
        let display = "planner-plugin/tests/modes_spec.lua";
        let run = |filter: &'static str| {
            let (file, display) = (file.clone(), display.to_string());
            async move {
                let report = run_file(&file, &display, Some(filter), |_| Ok(NoHost)).await;
                report.cases.into_iter().map(|c| c.name).collect::<Vec<_>>()
            }
        };
        assert_eq!(run("planner").await, Vec::<String>::new());
        assert_eq!(run("plan").await, ["plan exactly"]);
        assert_eq!(run("modes_spec").await, ["lists the modes", "plan exactly"]);
    }
}
