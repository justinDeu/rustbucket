//! The decision in front of every tool call: run it, ask the user, or refuse.
//!
//! The loop calls a [`ToolGate`] for each call of a batch before any runs.
//! [`PermissionEngine`] is the gate the daemon uses: the mode's rules and the
//! standing allows decide the call, then the path-scope check decides each
//! directory the call reaches outside the workspace. [`AllowAll`] is for a
//! host that runs every call, such as a worker in a sandbox.

use crate::permissions::path_scope::{ScopeGate, ScopeVerdict};
use crate::permissions::request::{
    EFFECT_READ_ONLY_TAG, PermissionRequest, ResourceKind, build_permission_request,
};
use crate::permissions::{Decided, PermissionEffect, PermissionEngine, ToolName};
use crate::plan::PLAN_FILE_TAG;
use crate::scope::{ScopeNeed, ScopeRoots, absolute, canonicalize_lenient, scope_needs};
use crate::{PermissionParamSpec, ToolDescriptor};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rb_schema::tool::ToolEffect;
use std::path::Path;

/// The call a gate judges.
pub struct GateCall<'a> {
    pub name: &'a str,
    pub descriptor: &'a ToolDescriptor,
    pub input: &'a serde_json::Value,
}

/// Who is calling, in which mode, and the directories the session may use.
pub struct GateContext<'a> {
    pub session_id: &'a str,
    pub mode: &'a str,
    pub cwd: &'a Path,
    pub scope: &'a ScopeRoots,
}

/// What a gate decided about one call.
#[derive(Debug, PartialEq, Eq)]
pub enum GateDecision {
    /// The call may run. `settled` lists the directories outside the
    /// workspace it may use: the run opens exactly these.
    ///
    /// `repo_programs_off` says a shell call runs with the programs a
    /// repository's own config names turned off
    /// (`rb_tools::git_guard`), whatever the mode says: the read-only
    /// catalog vouched for the command, and no person approved the call, so
    /// the catalog's vouch is all there is.
    Allow {
        settled: Vec<ScopeNeed>,
        repo_programs_off: bool,
    },
    /// The user must decide.
    Ask(AskInfo),
    /// The call is refused. The reason is the tool result.
    Deny { reason: String },
}

/// Where a tool-level Ask came from. Only a mode default can be considered
/// for automatic review; neither empty rule IDs nor the reason are evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskOrigin {
    ModeDefault,
    ToolDefault,
    Rule,
    Hook,
    Ancestor,
}

/// Why a call asks, and what an approval opens.
#[derive(Debug, PartialEq, Eq)]
pub struct AskInfo {
    pub origin: AskOrigin,
    /// The policy's reason, when it gave one.
    pub reason: Option<String>,
    pub matched_rules: Vec<String>,
    /// Whether the tool's own request asked. When only the path scope asked,
    /// a standing answer covers the directories and not the tool.
    pub tool_asked: bool,
    /// Directories outside the workspace the user is asked to open.
    pub scope: Vec<ScopeNeed>,
    /// Everything the call may use outside the workspace once approved:
    /// `scope` plus the directories the policy allowed.
    pub settled: Vec<ScopeNeed>,
    /// Whether an answer for the session or the project may settle it. Not
    /// when a rule the config wrote asked, or a checkpoint: the card then
    /// offers this call alone.
    pub standing: bool,
    /// The checkpoint rule that asked, when one did: a question for the
    /// user every time, which `--on-ask allow` does not answer.
    pub checkpoint: Option<String>,
    /// What the auto reviewer made of the call, once a review or a skip
    /// settled it into this ask. The gate never sets it. Boxed: most asks
    /// carry none.
    pub auto_review: Option<Box<rb_schema::approval::AutoReviewSummary>>,
}

impl AskInfo {
    /// A scope checkpoint is separate from the tool-level decision.
    pub fn eligible_for_auto_review(&self) -> bool {
        self.origin == AskOrigin::ModeDefault && self.scope.is_empty()
    }
}

/// Judges a tool call before it runs. An `Err` is a call that cannot be
/// judged: the loop records it as the call's error and runs nothing.
#[async_trait]
pub trait ToolGate: Send + Sync {
    async fn check(&self, call: &GateCall<'_>, ctx: &GateContext<'_>) -> Result<GateDecision>;
}

/// The effect a tool declares for a call no rule decides.
fn declared_default(descriptor: &ToolDescriptor) -> Option<PermissionEffect> {
    descriptor
        .permission
        .params
        .iter()
        .find_map(|param| match param {
            PermissionParamSpec::DefaultEffect { effect } => Some(match effect {
                ToolEffect::Allow => PermissionEffect::Allow,
                ToolEffect::Ask => PermissionEffect::Ask,
            }),
            _ => None,
        })
}

#[async_trait]
impl ToolGate for PermissionEngine {
    async fn check(&self, call: &GateCall<'_>, ctx: &GateContext<'_>) -> Result<GateDecision> {
        let mut request = build_permission_request(
            ctx.session_id,
            ctx.mode,
            call.descriptor,
            call.input,
            ctx.cwd,
            ctx.scope,
        )
        .map_err(|e| anyhow!("permission request build failed: {e}"))?;
        tag_plan_file(&mut request, ctx);
        let auto = self.auto_review_config(ctx.mode).is_some();
        let protected_config = auto && self.writes_protected_config(&request);
        let mut decision = self
            .evaluate_mode(&mut request, ctx.mode)
            .map_err(|e| anyhow!("permission evaluation failed: {e}"))?;
        // Preserve manual modes' owner-grant precedence. Only Auto adds the
        // stricter checkpoint ordering needed around model-authorized calls.
        // No card answer beats a deny or what a config rule decided.
        if !auto
            && self.card_answer_may_settle(&decision)
            && let Some(standing) = self.standing_tool_allow(&request, ctx.mode)?
        {
            decision = standing;
        }
        // No rule spoke, so the mode's default decided. A tool that declares
        // its own default replaces it.
        let mut origin = if protected_config {
            if decision.effect != PermissionEffect::Deny {
                decision.effect = PermissionEffect::Ask;
                decision.reason = Some("Protected configuration requires explicit approval".into());
            }
            // Repository and harness configuration can execute programs on
            // the next innocent tool call. A model review is not owner consent
            // to change either, even when no Lua rule matched.
            AskOrigin::Rule
        } else if !decision.matched_rules.is_empty() {
            AskOrigin::Rule
        } else if self.honors_tool_defaults(ctx.mode)
            && let Some(effect) = declared_default(call.descriptor)
        {
            decision.effect = effect;
            decision.reason = None;
            AskOrigin::ToolDefault
        } else {
            AskOrigin::ModeDefault
        };
        // The mode's `decide` function speaks last for a call no rule settled.
        // Its ask is a config rule's: the reviewer never sees it and no
        // standing answer covers it. An error asks as well.
        if origin == AskOrigin::ModeDefault
            && decision.effect == PermissionEffect::Ask
            && let Some(decider) = self.mode_decider(ctx.mode)
        {
            match decider.decide(&request).await {
                Ok(None | Some(Decided::Review)) => {}
                Ok(Some(Decided::Allow)) => {
                    decision.effect = PermissionEffect::Allow;
                    decision.reason = None;
                }
                Ok(Some(Decided::Deny)) => {
                    decision.effect = PermissionEffect::Deny;
                    decision.reason = Some("denied by the mode's decide function".into());
                }
                Ok(Some(Decided::Ask)) => {
                    decision.reason = Some("the mode's decide function asks".into());
                    decision.from_config = true;
                    origin = AskOrigin::Rule;
                }
                Err(error) => {
                    tracing::warn!(mode = ctx.mode, %error, "the decide function failed");
                    decision.reason = Some(format!("the mode's decide function failed: {error}"));
                    decision.from_config = true;
                    origin = AskOrigin::Rule;
                }
            }
        }
        // A standing grant is explicit owner authority, but not permission to
        // bypass a rule, a tool-declared checkpoint, protected configuration,
        // hooks, or the independent path-scope gate below.
        if origin == AskOrigin::ModeDefault
            && decision.effect == PermissionEffect::Ask
            && let Some(standing) = self
                .standing_tool_allow(&request, ctx.mode)
                .map_err(|e| anyhow!("standing permission evaluation failed: {e}"))?
        {
            decision = standing;
        }

        // A file tool that reaches outside the workspace roots needs a
        // second decision, about the directory. It never loosens the
        // tool's own: the stricter effect stands.
        let tool_asked = decision.effect == PermissionEffect::Ask;
        let mut scope: Vec<ScopeNeed> = Vec::new();
        let mut settled: Vec<ScopeNeed> = Vec::new();
        if matches!(
            decision.effect,
            PermissionEffect::Allow | PermissionEffect::Ask
        ) {
            let gate = ScopeGate {
                engine: self,
                session_id: ctx.session_id,
                mode: ctx.mode,
                cwd: ctx.cwd,
                scope: ctx.scope,
            };
            match gate.check(&ToolName::from_str(call.name), call.descriptor, call.input)? {
                ScopeVerdict::Clear { allowed } => settled = allowed,
                ScopeVerdict::Deny { reason } => {
                    decision.effect = PermissionEffect::Deny;
                    decision.reason = Some(reason);
                }
                ScopeVerdict::Ask {
                    needs,
                    allowed,
                    reason,
                    matched_rules,
                } => {
                    decision.reason = match decision.reason.take() {
                        Some(tool_reason) if tool_asked => Some(format!("{tool_reason}. {reason}")),
                        _ => Some(reason),
                    };
                    decision.effect = PermissionEffect::Ask;
                    decision.matched_rules.extend(matched_rules);
                    settled = allowed;
                    settled.extend(needs.iter().cloned());
                    scope = needs;
                }
            }
        }

        match decision.effect {
            PermissionEffect::Allow => Ok(GateDecision::Allow {
                settled,
                repo_programs_off: call.name == "shell"
                    && request.tags.iter().any(|tag| tag == EFFECT_READ_ONLY_TAG),
            }),
            PermissionEffect::Deny => Ok(GateDecision::Deny {
                reason: decision
                    .reason
                    .unwrap_or_else(|| "permission denied by mode policy".to_string()),
            }),
            PermissionEffect::Ask => Ok(GateDecision::Ask(AskInfo {
                origin,
                standing: self.card_answer_may_settle(&decision),
                checkpoint: self.checkpoint_of(&decision),
                reason: decision.reason,
                matched_rules: decision.matched_rules,
                tool_asked,
                scope,
                settled,
                auto_review: None,
            })),
            PermissionEffect::Pass => Err(anyhow!("permission decision returned Pass; refusing")),
        }
    }
}

/// Tag the request `plan.file` when every path it names is the session's
/// plan file. A path that does not exist yet resolves the way the file tools
/// resolve it, so a first write is recognized too. A call with no path is
/// never the plan file.
fn tag_plan_file(request: &mut PermissionRequest, ctx: &GateContext<'_>) {
    let Some(plan) = ctx.scope.plan_file() else {
        return;
    };
    let paths: Vec<&str> = request
        .resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Path)
        .map(|resource| resource.raw.as_str())
        .collect();
    if paths.is_empty() {
        return;
    }
    let only_plan = paths
        .iter()
        .all(|raw| canonicalize_lenient(&absolute(raw, ctx.cwd)).is_some_and(|path| path == plan));
    if only_plan {
        request.tags.push(PLAN_FILE_TAG.to_string());
    }
}

/// A gate that runs every call and opens every directory it names outside
/// the workspace.
pub struct AllowAll;

#[async_trait]
impl ToolGate for AllowAll {
    async fn check(&self, call: &GateCall<'_>, ctx: &GateContext<'_>) -> Result<GateDecision> {
        Ok(GateDecision::Allow {
            settled: scope_needs(call.descriptor, call.input, ctx.cwd, ctx.scope),
            repo_programs_off: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;
    use crate::permissions::{PermissionMode, PermissionRegistry};
    use crate::read_file::ReadFileTool;
    use crate::scope::PathAccess;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    struct Fixture {
        _dir: tempfile::TempDir,
        cwd: std::path::PathBuf,
        outside: std::path::PathBuf,
        tool: ReadFileTool,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let cwd = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("f.txt"), "x").unwrap();
        Fixture {
            _dir: dir,
            cwd,
            outside,
            tool: ReadFileTool::new(),
        }
    }

    fn engine(default_effect: PermissionEffect) -> PermissionEngine {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "m".to_string(),
            label: "M".to_string(),
            description: None,
            default_effect,
            rule_ids: Vec::new(),
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        PermissionEngine::new(Arc::new(Mutex::new(registry)))
    }

    async fn check(gate: &dyn ToolGate, f: &Fixture) -> GateDecision {
        let scope = ScopeRoots::new(&f.cwd, &[], None);
        let input = json!({ "path": f.outside.join("f.txt").to_str().unwrap() });
        gate.check(
            &GateCall {
                name: "read_file",
                descriptor: f.tool.descriptor(),
                input: &input,
            },
            &GateContext {
                session_id: "s",
                mode: "m",
                cwd: &f.cwd,
                scope: &scope,
            },
        )
        .await
        .expect("check")
    }

    fn need(f: &Fixture) -> ScopeNeed {
        ScopeNeed {
            dir: f.outside.clone(),
            access: PathAccess::Read,
            path: f.outside.join("f.txt").to_string_lossy().to_string(),
        }
    }

    fn plan_scope(f: &Fixture) -> (ScopeRoots, std::path::PathBuf) {
        let dir = f.cwd.parent().unwrap().join("plans").join("s1");
        std::fs::create_dir_all(&dir).unwrap();
        let plan = crate::plan::PlanFile::new(dir.join("plan.md"));
        let scope = ScopeRoots::new(&f.cwd, &[], None).with_plan_file(&plan);
        (scope, dir.join("plan.md"))
    }

    fn tagged(f: &Fixture, scope: &ScopeRoots, path: &str) -> bool {
        let tool = crate::write_file::WriteFileTool::new();
        let input = json!({ "path": path, "content": "x" });
        let mut request = build_permission_request(
            "s",
            "m",
            tool.descriptor(),
            &input,
            &f.cwd,
            &ScopeRoots::new(&f.cwd, &[], None),
        )
        .expect("request");
        tag_plan_file(
            &mut request,
            &GateContext {
                session_id: "s",
                mode: "m",
                cwd: &f.cwd,
                scope,
            },
        );
        request.tags.iter().any(|tag| tag == PLAN_FILE_TAG)
    }

    /// A descriptor for a tool a script defined, with the given params.
    fn declared(params: Vec<PermissionParamSpec>) -> ToolDescriptor {
        ToolDescriptor {
            name: "mine".to_string(),
            description: "d".to_string(),
            input_schema: json!({"type": "object"}),
            category: crate::ToolCategory::Other,
            permission: crate::ToolPermissionSpec {
                category: crate::ToolCategory::Other,
                params,
            },
            concurrency: crate::Concurrency::Exclusive,
        }
    }

    async fn decide(gate: &dyn ToolGate, f: &Fixture, descriptor: &ToolDescriptor) -> GateDecision {
        let scope = ScopeRoots::new(&f.cwd, &[], None);
        let input = json!({});
        gate.check(
            &GateCall {
                name: &descriptor.name,
                descriptor,
                input: &input,
            },
            &GateContext {
                session_id: "s",
                mode: "m",
                cwd: &f.cwd,
                scope: &scope,
            },
        )
        .await
        .expect("check")
    }

    #[derive(Debug)]
    struct Fixed(Result<Option<Decided>, String>);

    #[async_trait]
    impl crate::permissions::ModeDecider for Fixed {
        async fn decide(
            &self,
            _: &crate::permissions::PermissionRequest,
        ) -> Result<Option<Decided>, String> {
            self.0.clone()
        }
    }

    async fn decided(answer: Result<Option<Decided>, String>) -> GateDecision {
        let f = fixture();
        let gate = engine(PermissionEffect::Ask);
        gate.registry()
            .lock()
            .unwrap()
            .set_decider("m", Arc::new(Fixed(answer)));
        decide(&gate, &f, &declared(Vec::new())).await
    }

    #[tokio::test]
    async fn a_decide_ask_is_a_config_ask_the_reviewer_never_sees() {
        for answer in [Ok(Some(Decided::Ask)), Err("raised".to_string())] {
            let GateDecision::Ask(ask) = decided(answer).await else {
                panic!("expected an ask");
            };
            assert_eq!(ask.origin, AskOrigin::Rule);
            assert!(!ask.eligible_for_auto_review());
            assert!(!ask.standing, "no standing answer covers it");
        }
    }

    #[tokio::test]
    async fn decide_allow_deny_and_review_settle_a_call_no_rule_did() {
        assert!(matches!(
            decided(Ok(Some(Decided::Allow))).await,
            GateDecision::Allow { .. }
        ));
        assert!(matches!(
            decided(Ok(Some(Decided::Deny))).await,
            GateDecision::Deny { .. }
        ));
        for answer in [Ok(Some(Decided::Review)), Ok(None)] {
            let GateDecision::Ask(ask) = decided(answer).await else {
                panic!("expected an ask");
            };
            assert!(
                ask.eligible_for_auto_review(),
                "the reviewer still judges it"
            );
        }
    }

    fn scope_gate_over<'a>(
        gate: &'a PermissionEngine,
        f: &'a Fixture,
        scope: &'a ScopeRoots,
    ) -> ScopeGate<'a> {
        ScopeGate {
            engine: gate,
            session_id: "s",
            mode: "m",
            cwd: &f.cwd,
            scope,
        }
    }

    // Regression: a session answer on a denied read inside the workspace added
    // a root that already existed, so the next read of the file asked again.
    #[test]
    fn a_session_answer_on_a_denied_read_settles_that_exact_path() {
        let f = fixture();
        std::fs::write(f.cwd.join(".env"), "K=1").unwrap();
        std::fs::write(f.cwd.join("sub.env"), "K=1").unwrap();
        let gate = engine(PermissionEffect::Ask);
        gate.registry().lock().unwrap().set_read_deny(vec![
            format!("{}/**/*.env", f.cwd.display()),
            "**/.env".into(),
        ]);
        let scope = ScopeRoots::new(&f.cwd, &[], None);
        let scope_gate = scope_gate_over(&gate, &f, &scope);
        let tool = ReadFileTool::new();
        let ask = |path: &str| {
            matches!(
                scope_gate
                    .check(
                        &ToolName::from_str("read_file"),
                        tool.descriptor(),
                        &json!({ "path": path }),
                    )
                    .unwrap(),
                ScopeVerdict::Ask { .. }
            )
        };
        assert!(ask(".env"));
        gate.grant_denied_read(".env", &f.cwd);
        assert!(!ask(".env"), "the second read does not ask");
        assert!(ask("sub.env"), "only the exact path is granted");
    }

    #[test]
    fn a_search_root_above_a_denied_path_asks_unless_the_tool_filters_its_walk() {
        let f = fixture();
        let home = f.outside.join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let gate = engine(PermissionEffect::Allow);
        gate.registry()
            .lock()
            .unwrap()
            .set_read_deny(vec![format!("{}/.ssh/**", home.display())]);
        let scope = ScopeRoots::new(&home, &[], None);
        let scope_gate = scope_gate_over(&gate, &f, &scope);
        let tool = ReadFileTool::new();
        let found = |name: &str| {
            scope_gate
                .sensitive_inside(
                    &ToolName::from_str(name),
                    tool.descriptor(),
                    &json!({ "path": home.to_str().unwrap() }),
                )
                .len()
        };
        assert_eq!(found("custom_search"), 1);
        assert_eq!(found("grep"), 0);
        assert!(gate.read_reaches_denied(home.to_str().unwrap(), &f.cwd));
        assert!(!gate.read_reaches_denied(f.cwd.to_str().unwrap(), &f.cwd));
    }

    #[test]
    fn the_harness_credential_files_are_denied_inside_the_workspace_by_path() {
        let f = fixture();
        let data = f.outside.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let gate = engine(PermissionEffect::Allow).with_harness_dirs([data.clone()]);
        for name in ["auth.json", "credentials.json", "secrets.json"] {
            let path = data.join(name);
            assert!(
                gate.read_is_denied(&data, path.to_str().unwrap(), &f.cwd),
                "{name}"
            );
        }
        // The rest of the data dir stays readable where a workspace holds it.
        let other = data.join("project/notes.txt");
        assert!(!gate.read_is_denied(other.parent().unwrap(), other.to_str().unwrap(), &f.cwd));
    }

    #[test]
    fn a_denied_read_inside_the_workspace_is_found() {
        let f = fixture();
        std::fs::write(f.cwd.join(".env"), "K=1").unwrap();
        std::fs::write(f.cwd.join("a.txt"), "x").unwrap();
        let gate = engine(PermissionEffect::Allow);
        let scope = ScopeRoots::new(&f.cwd, &[], None);
        let scope_gate = ScopeGate {
            engine: &gate,
            session_id: "s",
            mode: "m",
            cwd: &f.cwd,
            scope: &scope,
        };
        let tool = ReadFileTool::new();
        let found = |path: &str| {
            scope_gate
                .sensitive_inside(
                    &ToolName::from_str("read_file"),
                    tool.descriptor(),
                    &json!({ "path": path }),
                )
                .len()
        };
        assert_eq!(found(".env"), 1);
        assert_eq!(found("a.txt"), 0);
    }

    // Regression: a card asked by a rule of the config offered "for the
    // session" and "for the project", answers that can never settle it.
    #[tokio::test]
    async fn a_card_a_config_rule_asked_offers_no_standing_answer() {
        let f = fixture();
        let gate = engine(PermissionEffect::Ask);
        let descriptor = declared(Vec::new());
        let GateDecision::Ask(soft) = decide(&gate, &f, &descriptor).await else {
            panic!("the mode's default asks")
        };
        assert!(soft.standing);
        gate.registry().lock().unwrap().add_config_rule(
            crate::permissions::RuleLayer::User,
            PermissionEffect::Ask,
            crate::permissions::RuleMatcher {
                tool: Some(ToolName::from_str("mine")),
                ..Default::default()
            },
            None,
            "init.lua:1".into(),
        );
        let GateDecision::Ask(ask) = decide(&gate, &f, &descriptor).await else {
            panic!("the config asks")
        };
        assert!(!ask.standing);
        let grants = PermissionEngine::approval_grants(
            &ToolName::from_str("mine"),
            &json!({}),
            &f.cwd,
            ask.tool_asked,
            &ask.scope,
            ask.standing,
        )
        .unwrap();
        assert!(grants.standing_scopes.is_empty());
    }

    #[tokio::test]
    async fn a_tools_declared_default_replaces_the_modes_when_no_rule_decides() {
        let f = fixture();
        let allow = declared(vec![PermissionParamSpec::DefaultEffect {
            effect: ToolEffect::Allow,
        }]);
        let ask = declared(vec![PermissionParamSpec::DefaultEffect {
            effect: ToolEffect::Ask,
        }]);
        let plain = declared(Vec::new());
        let strict = engine(PermissionEffect::Ask);
        assert!(matches!(
            decide(&strict, &f, &plain).await,
            GateDecision::Ask(_)
        ));
        assert!(matches!(
            decide(&strict, &f, &allow).await,
            GateDecision::Allow { .. }
        ));
        let lax = engine(PermissionEffect::Allow);
        assert!(matches!(
            decide(&lax, &f, &ask).await,
            GateDecision::Ask(AskInfo {
                origin: AskOrigin::ToolDefault,
                standing: true,
                ..
            })
        ));
        assert!(matches!(
            decide(&strict, &f, &plain).await,
            GateDecision::Ask(AskInfo {
                origin: AskOrigin::ModeDefault,
                standing: true,
                ..
            })
        ));
        let GateDecision::Ask(default_ask) = decide(&strict, &f, &plain).await else {
            unreachable!()
        };
        assert!(default_ask.eligible_for_auto_review());
        let GateDecision::Ask(declared_ask) = decide(&lax, &f, &ask).await else {
            unreachable!()
        };
        assert!(!declared_ask.eligible_for_auto_review());
        assert!(matches!(
            decide(&lax, &f, &plain).await,
            GateDecision::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn the_fallback_mode_asks_even_when_a_tool_declares_allow() {
        let f = fixture();
        let allow = declared(vec![PermissionParamSpec::DefaultEffect {
            effect: ToolEffect::Allow,
        }]);
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "m".to_string(),
            ..PermissionMode::fallback()
        });
        let fallback = PermissionEngine::new(Arc::new(Mutex::new(registry)));
        assert!(matches!(
            decide(&fallback, &f, &allow).await,
            GateDecision::Ask(AskInfo {
                origin: AskOrigin::ModeDefault,
                standing: true,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_rule_that_matches_beats_the_tools_declared_default() {
        let f = fixture();
        let mut registry = PermissionRegistry::default();
        registry.register_rule(crate::permissions::PermissionRule {
            id: "deny-mine".to_string(),
            effect: PermissionEffect::Deny,
            matcher: crate::permissions::RuleMatcher {
                tool: Some(crate::permissions::ToolName::from_str("mine")),
                ..Default::default()
            },
            reason: Some("no".to_string()),
            enabled: true,
        });
        registry.register_mode(PermissionMode {
            name: "m".to_string(),
            label: "M".to_string(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec!["deny-mine".to_string()],
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        let gate = PermissionEngine::new(Arc::new(Mutex::new(registry)));
        let allow = declared(vec![PermissionParamSpec::DefaultEffect {
            effect: ToolEffect::Allow,
        }]);
        assert_eq!(
            decide(&gate, &f, &allow).await,
            GateDecision::Deny {
                reason: "no".to_string()
            }
        );
    }

    #[tokio::test]
    async fn explicit_ask_rule_is_not_a_mode_default() {
        let f = fixture();
        let mut registry = PermissionRegistry::default();
        registry.register_rule(crate::permissions::PermissionRule {
            id: "ask-mine".into(),
            effect: PermissionEffect::Ask,
            matcher: crate::permissions::RuleMatcher {
                tool: Some(crate::permissions::ToolName::from_str("mine")),
                ..Default::default()
            },
            reason: Some("explicit checkpoint".into()),
            enabled: true,
        });
        registry.register_mode(PermissionMode {
            name: "m".into(),
            label: "M".into(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec!["ask-mine".into()],
            standing_allows: true,
            repo_programs: true,
            auto_review: None,
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        let gate = PermissionEngine::new(Arc::new(Mutex::new(registry)));
        let GateDecision::Ask(ask) = decide(&gate, &f, &declared(vec![])).await else {
            panic!("expected Ask")
        };
        assert_eq!(ask.origin, AskOrigin::Rule);
        assert!(!ask.eligible_for_auto_review());
    }

    #[tokio::test]
    async fn auto_config_write_is_an_explicit_checkpoint() {
        let f = fixture();
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "custom-review".into(),
            label: "Custom".into(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec![],
            standing_allows: false,
            repo_programs: true,
            auto_review: Some(Default::default()),
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        let engine = PermissionEngine::new(Arc::new(Mutex::new(registry)));
        let tool = crate::write_file::WriteFileTool::new();
        let scope = ScopeRoots::new(&f.cwd, &[], None);
        for path in [
            ".rustbucket/init.lua",
            ".git/config",
            ".cargo/config.toml",
            ".env",
            "package.json",
            "ordinary.txt",
        ] {
            let input = json!({"path": path, "content": "test"});
            let decision = engine
                .check(
                    &GateCall {
                        name: "write_file",
                        descriptor: tool.descriptor(),
                        input: &input,
                    },
                    &GateContext {
                        session_id: "s",
                        mode: "custom-review",
                        cwd: &f.cwd,
                        scope: &scope,
                    },
                )
                .await
                .unwrap();
            let GateDecision::Ask(ask) = decision else {
                panic!("expected ask for {path}")
            };
            assert_eq!(
                ask.eligible_for_auto_review(),
                path == "ordinary.txt",
                "{path}"
            );
        }
    }

    /// Whether an Auto write to `path` goes to the owner (not eligible for
    /// the reviewer) under `engine`.
    async fn auto_write_goes_to_owner(engine: &PermissionEngine, cwd: &Path, path: &str) -> bool {
        auto_write_with_roots(engine, cwd, &[], path).await
    }

    async fn auto_write_with_roots(
        engine: &PermissionEngine,
        cwd: &Path,
        roots: &[crate::scope::WorkspaceRoot],
        path: &str,
    ) -> bool {
        let scope = ScopeRoots::new(cwd, roots, None);
        auto_write_with_scope(engine, cwd, &scope, path).await
    }

    async fn auto_write_with_scope(
        engine: &PermissionEngine,
        cwd: &Path,
        scope: &ScopeRoots,
        path: &str,
    ) -> bool {
        let tool = crate::write_file::WriteFileTool::new();
        let input = json!({"path": path, "content": "test"});
        let decision = engine
            .check(
                &GateCall {
                    name: "write_file",
                    descriptor: tool.descriptor(),
                    input: &input,
                },
                &GateContext {
                    session_id: "s",
                    mode: "custom-review",
                    cwd,
                    scope,
                },
            )
            .await
            .unwrap();
        match decision {
            GateDecision::Ask(ask) => !ask.eligible_for_auto_review(),
            other => panic!("expected ask for {path}, got {other:?}"),
        }
    }

    fn auto_registry() -> Arc<Mutex<PermissionRegistry>> {
        let mut registry = PermissionRegistry::default();
        registry.register_mode(PermissionMode {
            name: "custom-review".into(),
            label: "Custom".into(),
            description: None,
            default_effect: PermissionEffect::Ask,
            rule_ids: vec![],
            standing_allows: false,
            repo_programs: true,
            auto_review: Some(Default::default()),
            honor_tool_defaults: true,
            launch_only: false,
            inherit_env: false,
        });
        Arc::new(Mutex::new(registry))
    }

    #[tokio::test]
    async fn harness_files_are_protected_by_location_not_by_name() {
        let f = fixture();
        let config = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let roots = [config.path(), data.path()].map(|dir| crate::scope::WorkspaceRoot {
            path: dir.to_string_lossy().into_owned(),
            access: crate::scope::RootAccess::ReadWrite,
        });
        let engine = PermissionEngine::new(auto_registry())
            .with_harness_dirs([config.path().to_path_buf(), data.path().to_path_buf()]);
        for path in [
            config.path().join("init.lua"),
            config.path().join("lua/mine.lua"),
            data.path().join("secrets.json"),
            data.path().join("state.json"),
            data.path().join("sub/dir/notes.txt"),
        ] {
            // The dirs are workspace roots, so only the protection asks.
            assert!(
                auto_write_with_roots(&engine, &f.cwd, &roots, path.to_str().unwrap()).await,
                "{path:?}"
            );
        }
        // The same dirs without the protection are ordinary: an engine told
        // of no harness dir lets the reviewer see the write.
        let plain = PermissionEngine::new(auto_registry());
        assert!(
            !auto_write_with_roots(
                &plain,
                &f.cwd,
                &roots,
                config.path().join("init.lua").to_str().unwrap()
            )
            .await
        );
        // The same names in a project are ordinary files.
        for path in ["config.json", "state.json", "secrets.json", "auth.json"] {
            assert!(
                !auto_write_goes_to_owner(&engine, &f.cwd, path).await,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn the_plan_file_in_the_data_dir_is_the_one_write_there_the_reviewer_sees() {
        let f = fixture();
        let data = tempfile::tempdir().unwrap();
        let data_path = std::fs::canonicalize(data.path()).unwrap();
        let plan_dir = data_path.join("sessions/s1");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let plan = crate::plan::PlanFile::new(plan_dir.join("plan.md"));
        let scope = ScopeRoots::new(&f.cwd, &[], None).with_plan_file(&plan);
        let engine = PermissionEngine::new(auto_registry()).with_harness_dirs([data_path.clone()]);
        let plan_path = plan_dir.join("plan.md");
        assert!(!auto_write_with_scope(&engine, &f.cwd, &scope, plan_path.to_str().unwrap()).await);
        // Any other file there goes to the owner.
        let other = plan_dir.join("other.md");
        assert!(auto_write_with_scope(&engine, &f.cwd, &scope, other.to_str().unwrap()).await);
    }

    #[tokio::test]
    async fn a_plan_path_that_links_to_the_config_dir_is_not_the_plan_file() {
        let f = fixture();
        let config = tempfile::tempdir().unwrap();
        let config_path = std::fs::canonicalize(config.path()).unwrap();
        std::fs::write(config_path.join("init.lua"), "").unwrap();
        let data = tempfile::tempdir().unwrap();
        let data_path = std::fs::canonicalize(data.path()).unwrap();
        let plan_dir = data_path.join("sessions/s1");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let plan_path = plan_dir.join("plan.md");
        std::os::unix::fs::symlink(config_path.join("init.lua"), &plan_path).unwrap();
        let plan = crate::plan::PlanFile::new(&plan_path);
        let scope = ScopeRoots::new(&f.cwd, &[], None).with_plan_file(&plan);
        let engine =
            PermissionEngine::new(auto_registry()).with_harness_dirs([config_path, data_path]);
        assert!(auto_write_with_scope(&engine, &f.cwd, &scope, plan_path.to_str().unwrap()).await);
    }

    #[tokio::test]
    async fn a_symlinked_config_dir_is_protected_through_its_real_path() {
        let f = fixture();
        let real = tempfile::tempdir().unwrap();
        let real_path = std::fs::canonicalize(real.path()).unwrap();
        let link = f.cwd.join("cfg-link");
        std::os::unix::fs::symlink(&real_path, &link).unwrap();
        // The engine is told of the link; the write names the real dir.
        let engine = PermissionEngine::new(auto_registry()).with_harness_dirs([link.clone()]);
        let roots = [crate::scope::WorkspaceRoot {
            path: real_path.to_string_lossy().into_owned(),
            access: crate::scope::RootAccess::ReadWrite,
        }];
        let target = real_path.join("init.lua");
        assert!(auto_write_with_roots(&engine, &f.cwd, &roots, target.to_str().unwrap()).await);
        // And the other way: told of the real dir, written through the link.
        let engine = PermissionEngine::new(auto_registry()).with_harness_dirs([real_path]);
        assert!(auto_write_with_roots(&engine, &f.cwd, &[], "cfg-link/init.lua").await);
    }

    #[tokio::test]
    async fn the_protected_names_are_the_registrys() {
        let f = fixture();
        let registry = auto_registry();
        let engine = PermissionEngine::new(registry.clone());
        assert!(auto_write_goes_to_owner(&engine, &f.cwd, "package.json").await);
        // The user drops one and adds one.
        registry
            .lock()
            .unwrap()
            .set_protected(vec![".env".into(), "Makefile".into()]);
        assert!(!auto_write_goes_to_owner(&engine, &f.cwd, "package.json").await);
        assert!(auto_write_goes_to_owner(&engine, &f.cwd, "Makefile").await);
        assert!(auto_write_goes_to_owner(&engine, &f.cwd, ".env").await);
        // A project's names join; the user's own list does not drop them.
        registry
            .lock()
            .unwrap()
            .add_protected(vec!["justfile".into()]);
        registry.lock().unwrap().set_protected(vec![".env".into()]);
        assert!(auto_write_goes_to_owner(&engine, &f.cwd, "justfile").await);
        assert!(!auto_write_goes_to_owner(&engine, &f.cwd, "Makefile").await);
    }

    #[test]
    fn a_hook_or_ancestor_checkpoint_cannot_be_auto_reviewed() {
        for origin in [AskOrigin::Hook, AskOrigin::Ancestor] {
            let ask = AskInfo {
                origin,
                standing: true,
                checkpoint: None,
                reason: None,
                matched_rules: vec![],
                tool_asked: true,
                scope: vec![],
                settled: vec![],
                auto_review: None,
            };
            assert!(!ask.eligible_for_auto_review());
        }
    }

    #[test]
    fn a_call_that_names_only_the_plan_file_is_tagged_even_before_it_exists() {
        let f = fixture();
        let (scope, plan) = plan_scope(&f);
        assert!(!plan.exists());
        assert!(tagged(&f, &scope, plan.to_str().unwrap()));
        // A path that reaches the same file another way counts too.
        let roundabout = plan.parent().unwrap().join("..").join("s1").join("plan.md");
        assert!(tagged(&f, &scope, roundabout.to_str().unwrap()));
    }

    #[test]
    fn a_call_that_names_another_file_is_not_tagged() {
        let f = fixture();
        let (scope, plan) = plan_scope(&f);
        let sibling = plan.parent().unwrap().join("other.md");
        assert!(!tagged(&f, &scope, sibling.to_str().unwrap()));
        assert!(!tagged(&f, &scope, "notes.md"));
        // And a session with no plan file tags nothing.
        let none = ScopeRoots::new(&f.cwd, &[], None);
        assert!(!tagged(&f, &none, plan.to_str().unwrap()));
    }

    #[test]
    fn the_plan_directory_is_open_to_the_file_tools_without_a_scope_ask() {
        let f = fixture();
        let (scope, plan) = plan_scope(&f);
        let canonical = std::fs::canonicalize(plan.parent().unwrap()).unwrap();
        assert!(scope.allows(&canonical.join("plan.md"), PathAccess::Write));
        assert!(scope.allows(&canonical.join("plan.md"), PathAccess::Read));
        assert!(!scope.allows(&canonical.parent().unwrap().join("x"), PathAccess::Write));
    }

    #[tokio::test]
    async fn allow_all_settles_every_directory_the_call_names() {
        let f = fixture();
        assert_eq!(
            check(&AllowAll, &f).await,
            GateDecision::Allow {
                settled: vec![need(&f)],
                repo_programs_off: false
            }
        );
    }

    #[tokio::test]
    async fn the_engine_asks_about_an_outside_directory_its_mode_asks_about() {
        let f = fixture();
        match check(&engine(PermissionEffect::Ask), &f).await {
            GateDecision::Ask(info) => {
                assert!(info.tool_asked);
                assert_eq!(info.scope, vec![need(&f)]);
                assert!(!info.eligible_for_auto_review());
                assert_eq!(info.settled, vec![need(&f)]);
            }
            other => panic!("expected an ask, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_engine_allows_and_settles_what_its_mode_allows() {
        let f = fixture();
        assert_eq!(
            check(&engine(PermissionEffect::Allow), &f).await,
            GateDecision::Allow {
                settled: vec![need(&f)],
                repo_programs_off: false
            }
        );
    }

    #[tokio::test]
    async fn the_engine_denies_with_the_mode_reason() {
        let f = fixture();
        assert_eq!(
            check(&engine(PermissionEffect::Deny), &f).await,
            GateDecision::Deny {
                reason: "permission denied by mode policy".to_string()
            }
        );
    }
}
