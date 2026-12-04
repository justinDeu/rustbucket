//! Assembly: from the core texts, the files on disk and the session's
//! [`PromptPlan`] to the three blocks and the report of every section in
//! them (plugins 16.2 to 16.8).

use super::base::{self, BaseOverrides};
use super::env::{self, EnvFacts};
use super::instructions::{self, InstructionFile};
use super::sections::{
    ActKind, BUILD_BUDGET, BuildCtx, CoreFacts, DEFAULT_TOTAL_BYTES, PromptPlan, SectionAct,
    SectionBody, act_rank, is_protected, wrap_plugin_text,
};
use rb_schema::prompt::{
    Band, PromptConflict, PromptSectionInfo, PromptSnapshot, SectionText, Shape, SnapshotBlock,
};
use rb_schema::registry::{Layer, Origin};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The agent a session runs as: a child's definition, or the one a top-level
/// session takes in place of the base prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInput {
    pub name: String,
    pub prompt: String,
    /// The key of the agent's prompt function in the plan
    /// (`PromptPlan::agent_prompts`), which then makes the text in place of
    /// `prompt`.
    pub function: Option<String>,
}

/// What one assembly reads besides the plan.
#[derive(Clone, Debug)]
pub struct AssemblyInputs {
    pub cwd: PathBuf,
    pub agent: Option<AgentInput>,
    pub provider: String,
    pub model: String,
}

/// The session's side of an assembly: where its files are and what the
/// client added.
pub(super) struct Settings<'a> {
    pub config_dir: Option<&'a Path>,
    pub project_files: bool,
    pub shape: Shape,
    pub plan: &'a PromptPlan,
    /// The client's addition (`--append-system-prompt`).
    pub append: Option<&'a str>,
}

/// Where a section sits within its band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// Core text that leads its band.
    CoreHead,
    Plugin,
    User,
    Project,
    /// `APPEND_SYSTEM.md`, then the client's addition.
    Append,
    /// `core.reminders`, last in the role band.
    CoreTail,
}

/// One section while the prompt is assembled.
struct Slot {
    id: String,
    band: Band,
    group: Group,
    owner: Origin,
    body: Option<SectionBody>,
    text: Option<String>,
    replaced: Option<Origin>,
    shadowed: Vec<Origin>,
    offered: Vec<String>,
    omitted: Option<String>,
    /// A plugin's added section: its cap, and whether the total may drop it.
    max_bytes: Option<usize>,
    droppable: bool,
    /// The owner's load position, then the section's order, then the place
    /// it was registered at.
    sort: (usize, u8, usize),
    /// What the machine found for this core section, which its builder
    /// gets in its context, whoever wrote the builder.
    facts: Option<Arc<CoreFacts>>,
    /// The built-in copy of a core section whose body is the runtime
    /// component's builder: its text when the builder fails. A replacement
    /// drops it.
    builtin: Option<String>,
}

impl Slot {
    fn core(id: &str, band: Band, group: Group, text: Option<String>) -> Self {
        Slot {
            id: id.to_string(),
            band,
            group,
            owner: Origin::new(Layer::Builtin),
            facts: None,
            builtin: None,
            body: text.map(SectionBody::Text),
            text: None,
            replaced: None,
            shadowed: Vec::new(),
            offered: Vec::new(),
            omitted: None,
            max_bytes: None,
            droppable: false,
            sort: (0, 0, 0),
        }
    }

    fn plugin(&self) -> Option<&str> {
        match self.owner.layer {
            Layer::Plugin => self.owner.plugin.as_deref(),
            _ => None,
        }
    }

    /// The text as it stands in the prompt: wrapped when a plugin wrote it.
    fn rendered(&self) -> Option<String> {
        let text = self.text.as_deref()?;
        Some(match self.plugin() {
            Some(plugin) => wrap_plugin_text(plugin, &self.id, text),
            None => text.to_string(),
        })
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The directory holding `.git` at or above `cwd`.
pub(super) fn project_root(cwd: &Path) -> Option<String> {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(|dir| dir.to_string_lossy().into_owned())
}

/// Everything the prompt reads from disk.
#[derive(Default)]
struct PromptFiles {
    overrides: BaseOverrides,
    instructions: Vec<InstructionFile>,
}

async fn read_prompt_files(
    config_dir: Option<PathBuf>,
    project_files: bool,
    cwd: PathBuf,
    reads_base: bool,
    plan: &PromptPlan,
) -> PromptFiles {
    let names = instructions::Names::from_plan(plan);
    let caps = plan.instruction_caps;
    let read = tokio::task::spawn_blocking(move || PromptFiles {
        overrides: if reads_base {
            BaseOverrides::load(config_dir.as_deref(), &cwd, project_files)
        } else {
            BaseOverrides::default()
        },
        instructions: instructions::discover(config_dir.as_deref(), &cwd, &names, caps),
    });
    match read.await {
        Ok(files) => files,
        Err(err) => {
            // A turn must not fail because a prompt file could not be read.
            // The built-in prompt without instruction files still works.
            tracing::error!(error = %err, "reading system prompt files failed");
            PromptFiles::default()
        }
    }
}

/// Assemble the prompt of a session.
pub(super) async fn assemble(settings: &Settings<'_>, inputs: &AssemblyInputs) -> PromptSnapshot {
    let top = settings.shape == Shape::TopLevel;
    let (files, facts) = tokio::join!(
        read_prompt_files(
            settings.config_dir.map(Path::to_path_buf),
            settings.project_files,
            inputs.cwd.clone(),
            top,
            settings.plan,
        ),
        env::gather_env_facts(&inputs.cwd, &settings.plan.env),
    );
    if settings.plan.falls_back() {
        tracing::error!(
            "the runtime's prompt component defined no core.base section: it is off or failed, \
             so the system prompt is the built-in copy"
        );
    }
    tracing::info!(
        cwd = %inputs.cwd.display(),
        shape = ?settings.shape,
        agent = inputs.agent.as_ref().map(|a| a.name.as_str()),
        instruction_files = ?files.instructions.iter().map(|f| &f.path).collect::<Vec<_>>(),
        "assembled system prompt"
    );
    assemble_from(
        settings,
        inputs,
        &files.overrides,
        &files.instructions,
        &facts,
    )
    .await
}

/// [`assemble`] over files already read: the pure part.
async fn assemble_from(
    settings: &Settings<'_>,
    inputs: &AssemblyInputs,
    overrides: &BaseOverrides,
    instruction_files: &[InstructionFile],
    facts: &EnvFacts,
) -> PromptSnapshot {
    let shape = settings.shape;
    let top = shape == Shape::TopLevel;
    let agent = inputs.agent.as_ref().map(|a| a.name.as_str());
    let plan = settings.plan;
    let mut slots = core_slots(shape, inputs.agent.as_ref(), plan, instruction_files, facts);

    // The file the user keeps in place of the base prompt is the user's
    // replacement of `core.base`.
    let mut acts: Vec<SectionAct> = plan.acts.clone();
    if let Some(system) = &overrides.system {
        acts.push(SectionAct {
            section: "core.base".to_string(),
            owner: Origin {
                layer: if overrides.system_from_project {
                    Layer::Project
                } else {
                    Layer::User
                },
                plugin: None,
                source: Some("SYSTEM.md".to_string()),
            },
            agents: rb_schema::prompt::AgentScope::Top,
            kind: ActKind::Replace(SectionBody::Text(system.clone())),
        });
    }

    for (seq, added) in plan.added.iter().enumerate() {
        if !added.agents.covers(shape, agent) {
            continue;
        }
        let group = match added.owner.layer {
            Layer::Plugin => Group::Plugin,
            Layer::Project => Group::Project,
            _ => Group::User,
        };
        slots.push(Slot {
            id: added.id.clone(),
            band: added.band,
            group,
            owner: added.owner.clone(),
            body: Some(added.body.clone()),
            text: None,
            replaced: None,
            shadowed: Vec::new(),
            offered: Vec::new(),
            omitted: None,
            max_bytes: added.max_bytes,
            droppable: group == Group::Plugin,
            sort: (added.rank, added.order, seq),
            facts: None,
            builtin: None,
        });
    }
    if top && let Some(append) = &overrides.append {
        let project = overrides.append_from_project;
        let mut slot = Slot::core(
            if project {
                "project.append"
            } else {
                "user.append"
            },
            Band::Role,
            Group::Append,
            Some(append.clone()),
        );
        slot.owner = Origin {
            layer: if project { Layer::Project } else { Layer::User },
            plugin: None,
            source: Some("APPEND_SYSTEM.md".to_string()),
        };
        slot.sort = (0, 0, 0);
        slots.push(slot);
    }
    if let Some(append) = settings.append.filter(|text| !text.trim().is_empty()) {
        let mut slot = Slot::core(
            "session.append",
            Band::Role,
            Group::Append,
            Some(append.to_string()),
        );
        slot.owner = Origin::new(Layer::Session);
        slot.sort = (1, 0, 0);
        slots.push(slot);
    }

    let mut conflicts = Vec::new();
    apply_acts(&mut slots, &acts, shape, agent, &mut conflicts);
    for slot in &mut slots {
        slot.offered = plan
            .offers
            .iter()
            .filter(|offer| offer.section == slot.id)
            .map(|offer| offer.id.clone())
            .collect();
    }
    let ctx = BuildCtx {
        cwd: inputs.cwd.to_string_lossy().into_owned(),
        project_root: project_root(&inputs.cwd),
        agent: agent.map(str::to_string),
        is_child: shape == Shape::Child,
        provider: inputs.provider.clone(),
        model: inputs.model.clone(),
        facts: None,
    };
    let fallbacks = run_builders(&mut slots, &ctx).await;
    for slot in &mut slots {
        if slot.omitted.is_some() {
            continue;
        }
        match &slot.text {
            None => slot.omitted = Some("empty".to_string()),
            Some(text) => {
                if let Some(cap) = slot.max_bytes
                    && text.len() > cap
                {
                    tracing::warn!(section = %slot.id, bytes = text.len(), cap, "prompt section over its cap");
                    slot.omitted =
                        Some(format!("{} bytes, over its cap of {cap} bytes", text.len()));
                }
            }
        }
    }

    slots.sort_by_key(|slot| (slot.band, slot.group, slot.sort));
    let dropped = drop_over_total(
        &mut slots,
        plan.max_total_bytes.unwrap_or(DEFAULT_TOTAL_BYTES),
    );

    let mut blocks = Vec::with_capacity(3);
    for band in Band::ALL {
        let text = slots
            .iter()
            .filter(|slot| slot.band == band && slot.omitted.is_none())
            .filter_map(Slot::rendered)
            .collect::<Vec<_>>()
            .join("\n\n");
        // An empty text block is a request error at the provider.
        if !text.trim().is_empty() {
            blocks.push(SnapshotBlock {
                band,
                text,
                cache: band.cached(),
            });
        }
    }
    let sections = slots
        .iter()
        .map(|slot| {
            let raw = slot.text.as_deref().unwrap_or("");
            PromptSectionInfo {
                id: slot.id.clone(),
                band: slot.band,
                owner: slot.owner.clone(),
                replaced: slot.replaced.clone(),
                shadowed: slot.shadowed.clone(),
                offered: slot.offered.clone(),
                bytes: if slot.omitted.is_none() {
                    slot.rendered().map_or(0, |text| text.len() as u64)
                } else {
                    raw.len() as u64
                },
                sha256: sha256_hex(raw.as_bytes()),
                omitted: slot.omitted.clone(),
            }
        })
        .collect();
    let texts = slots
        .iter()
        .filter(|slot| slot.omitted.is_none())
        .filter_map(|slot| {
            Some(SectionText {
                id: slot.id.clone(),
                text: slot.text.clone()?,
            })
        })
        .collect();
    let mut conflicts_all = plan.conflicts.clone();
    conflicts_all.extend(conflicts);
    PromptSnapshot {
        shape,
        agent: agent.map(str::to_string),
        blocks,
        sections,
        conflicts: conflicts_all,
        dropped,
        plugins: plan.plugins.clone(),
        texts,
        fallbacks,
    }
}

/// The core sections of `shape`, in their fixed places. Their text is what
/// the runtime's `prompt` component defined. The built-in copy stands in for
/// a section the runtime's copy left out, or for every one when the
/// component is off or failed ([`PromptPlan::fills_in`]).
fn core_slots(
    shape: Shape,
    agent: Option<&AgentInput>,
    plan: &PromptPlan,
    instruction_files: &[InstructionFile],
    facts: &EnvFacts,
) -> Vec<Slot> {
    // The section `id` as the component defined it, or the built-in copy
    // where it fills in, or a slot that says a replacement left it out.
    let defined = |id: &str, band: Band, group: Group, builtin: &dyn Fn() -> Option<String>| {
        let mut slot = Slot::core(id, band, group, None);
        match plan.core_section(id) {
            Some(section) => {
                slot.body = Some(section.body.clone());
                slot.owner = section.owner.clone();
                if section.runtime && matches!(section.body, SectionBody::Build(_)) {
                    slot.builtin = builtin();
                }
            }
            None if plan.fills_in(id) => slot.body = builtin().map(SectionBody::Text),
            None => slot.omitted = Some(format!("the prompt component defines no {id}")),
        }
        slot
    };
    let mut slots = Vec::new();
    let mut head = |slot: Slot| {
        let mut slot = slot;
        slot.sort = (0, 0, slots.len());
        slots.push(slot);
    };
    let text = |id: &str, text: String| Slot::core(id, Band::Role, Group::CoreHead, Some(text));
    // The agent's own prompt: its text, or what its function makes.
    let agent_slot = |agent: Option<&AgentInput>| {
        let mut slot = text("core.agent", String::new());
        let Some(agent) = agent else {
            return slot;
        };
        match &agent.function {
            None => slot.body = Some(SectionBody::Text(agent.prompt.clone())),
            Some(key) => match plan.agent_prompts.get(key) {
                Some(body) => slot.body = Some(body.clone()),
                None => {
                    slot.body = None;
                    slot.omitted = Some(format!(
                        "the prompt function of agent {} is not in this session's registry",
                        agent.name
                    ));
                }
            },
        }
        slot
    };
    match (shape, agent) {
        // A top-level session that runs as an agent takes its prompt in
        // place of the base prompt, and is no subagent.
        (Shape::TopLevel, Some(agent)) => head(agent_slot(Some(agent))),
        // A replacement of the component orders its base prompt itself.
        (Shape::TopLevel, None) if plan.component_replaced && !plan.falls_back() => {
            for section in plan.core.iter().filter(|s| s.id.starts_with("core.base.")) {
                let mut slot = Slot::core(&section.id, Band::Role, Group::CoreHead, None);
                slot.body = Some(section.body.clone());
                slot.owner = section.owner.clone();
                head(slot);
            }
        }
        (Shape::TopLevel, None) => {
            for (id, core) in base::CORE_BASE {
                head(defined(id, Band::Role, Group::CoreHead, &|| {
                    Some(base::core_text(core))
                }));
            }
        }
        (Shape::Child, agent) => {
            head(agent_slot(agent));
            head(defined(
                "core.subagent",
                Band::Role,
                Group::CoreHead,
                &|| Some(base::subagent_contract()),
            ));
        }
    }
    slots.push(defined(
        "core.reminders",
        Band::Role,
        Group::CoreTail,
        &|| Some(base::reminders()),
    ));
    let mut found = defined("core.instructions", Band::Context, Group::CoreHead, &|| {
        instructions::render(instruction_files)
    });
    found.facts = Some(Arc::new(CoreFacts::Instructions(
        instruction_files.to_vec(),
    )));
    slots.push(found);
    let mut env = defined("core.env", Band::Env, Group::CoreHead, &|| {
        Some(env::format_env_block(facts))
    });
    env.facts = Some(Arc::new(CoreFacts::Env(facts.clone())));
    slots.push(env);
    slots
}

/// Apply the replacements, removals and selections that cover the session,
/// the highest word on each section winning (plugins 16.3).
fn apply_acts(
    slots: &mut Vec<Slot>,
    acts: &[SectionAct],
    shape: Shape,
    agent: Option<&str>,
    conflicts: &mut Vec<PromptConflict>,
) {
    let applying = |id: &str| -> Vec<&SectionAct> {
        let mut found: Vec<(usize, &SectionAct)> = acts
            .iter()
            .enumerate()
            .filter(|(_, act)| act.section == id && act.agents.covers(shape, agent))
            // No plugin act reaches a protected section, whatever the
            // registry let through.
            .filter(|(_, act)| !(act.owner.layer == Layer::Plugin && is_protected(id)))
            .collect();
        // The highest word first, and within one rank the latest.
        found.sort_by_key(|(index, act)| std::cmp::Reverse((act_rank(act), *index)));
        found.into_iter().map(|(_, act)| act).collect()
    };

    // `core.base` stands for every `core.base.*` section. What acted on one
    // of them lost to the group's word, and the report says so.
    let group_acts = applying("core.base");
    let mut swallowed: Vec<Origin> = Vec::new();
    if !group_acts.is_empty() && slots.iter().any(|s| s.id.starts_with("core.base.")) {
        let first = slots
            .iter()
            .position(|s| s.id.starts_with("core.base."))
            .expect("checked above");
        for member in slots.iter().filter(|s| s.id.starts_with("core.base.")) {
            for act in applying(&member.id) {
                if !swallowed.contains(&act.owner) {
                    swallowed.push(act.owner.clone());
                }
            }
        }
        slots.retain(|s| !s.id.starts_with("core.base."));
        let mut group = Slot::core("core.base", Band::Role, Group::CoreHead, None);
        group.sort = (0, 0, first);
        slots.insert(first, group);
    }

    for slot in slots.iter_mut() {
        let found = applying(&slot.id);
        let Some(winner) = found.first() else {
            continue;
        };
        // Two plugins on one section with no higher word: neither applies.
        if winner.owner.layer == Layer::Plugin {
            let rivals: Vec<&&SectionAct> = found
                .iter()
                .filter(|act| act.owner.layer == Layer::Plugin && act.owner != winner.owner)
                .collect();
            if !rivals.is_empty() {
                let mut owners: Vec<String> = std::iter::once(*winner)
                    .chain(rivals.iter().map(|act| **act))
                    .map(|act| rb_schema::prompt::owner_word(&act.owner))
                    .collect();
                owners.sort();
                owners.dedup();
                conflicts.push(PromptConflict {
                    section: slot.id.clone(),
                    owners,
                    scope: vec![agent.unwrap_or("top").to_string()],
                });
                continue;
            }
        }
        let previous = slot.owner.clone();
        slot.shadowed = found[1..]
            .iter()
            .filter(|act| act.owner != winner.owner)
            .map(|act| act.owner.clone())
            .collect();
        match &winner.kind {
            // Replacing text makes the section whole again, also one the
            // `prompt` component left out.
            ActKind::Replace(body) => {
                slot.body = Some(body.clone());
                slot.omitted = None;
                slot.builtin = None;
                slot.owner = winner.owner.clone();
                slot.replaced = Some(previous);
                // A replacement is whole text the owner chose: no cap of an
                // added section and nothing the total drops.
                slot.max_bytes = None;
                slot.droppable = false;
            }
            ActKind::Select { text, from, .. } => {
                slot.body = Some(SectionBody::Text(text.clone()));
                slot.omitted = None;
                slot.builtin = None;
                slot.owner = from.clone();
                slot.replaced = Some(previous);
                slot.max_bytes = None;
                slot.droppable = false;
            }
            ActKind::Remove => {
                slot.omitted = Some(format!(
                    "removed by {}",
                    rb_schema::prompt::owner_word(&winner.owner)
                ));
            }
        }
    }

    if let Some(group) = slots.iter_mut().find(|s| s.id == "core.base") {
        for owner in swallowed {
            if owner != group.owner && !group.shadowed.contains(&owner) {
                group.shadowed.push(owner);
            }
        }
    }
}

/// Run every builder at once under one shared deadline. A builder of the
/// runtime component's that fails or runs out of time leaves its built-in
/// copy in place, and the returned list says so: the instruction files and
/// the environment block never drop out because Lua failed.
async fn run_builders(slots: &mut [Slot], ctx: &BuildCtx) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + BUILD_BUDGET;
    let mut pending = Vec::new();
    for (index, slot) in slots.iter_mut().enumerate() {
        if slot.omitted.is_some() {
            continue;
        }
        match slot.body.take() {
            Some(SectionBody::Text(text)) => slot.text = nonblank(&text),
            Some(SectionBody::Build(builder)) => {
                let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
                let mut ctx = ctx.clone();
                ctx.facts = slot.facts.clone();
                let future = builder.build(ctx, budget);
                pending
                    .push(async move { (index, tokio::time::timeout_at(deadline, future).await) });
            }
            None => {}
        }
    }
    let mut fallbacks = Vec::new();
    for (index, result) in futures_util::future::join_all(pending).await {
        let slot = &mut slots[index];
        let failure = match result {
            Ok(Ok(text)) => {
                slot.text = text.as_deref().and_then(nonblank);
                continue;
            }
            Ok(Err(error)) => format!("builder failed: {error}"),
            Err(_) => format!(
                "builder ran past the {} s every builder shares",
                BUILD_BUDGET.as_secs()
            ),
        };
        match slot.builtin.take() {
            Some(builtin) => {
                tracing::error!(
                    section = %slot.id,
                    %failure,
                    "the prompt component's builder failed: the built-in copy stands in"
                );
                slot.text = nonblank(&builtin);
                fallbacks.push(format!(
                    "{}: {failure}. The built-in copy stands in",
                    slot.id
                ));
            }
            None => {
                tracing::warn!(section = %slot.id, %failure, "prompt section builder failed");
                slot.omitted = Some(failure);
            }
        }
    }
    fallbacks
}

fn nonblank(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Take plugin sections out until the prompt fits `max_total`: the env band
/// first, then context, then role, each in reverse load order. Core, user
/// and project text is never dropped.
fn drop_over_total(slots: &mut [Slot], max_total: usize) -> Vec<String> {
    let size = |slots: &[Slot]| -> usize {
        let parts: Vec<usize> = slots
            .iter()
            .filter(|slot| slot.omitted.is_none())
            .filter_map(|slot| slot.rendered().map(|text| text.len()))
            .collect();
        parts.iter().sum::<usize>() + 2 * parts.len().saturating_sub(1)
    };
    let mut dropped = Vec::new();
    if size(slots) <= max_total {
        return dropped;
    }
    let mut order: Vec<usize> = (0..slots.len())
        .filter(|&i| slots[i].droppable && slots[i].omitted.is_none())
        .collect();
    order.sort_by_key(|&i| {
        let band = match slots[i].band {
            Band::Env => 0,
            Band::Context => 1,
            Band::Role => 2,
        };
        (band, std::cmp::Reverse(slots[i].sort))
    });
    for i in order {
        if size(slots) <= max_total {
            break;
        }
        tracing::warn!(section = %slots[i].id, max_total, "prompt section dropped over the total");
        slots[i].omitted = Some(format!(
            "dropped: the prompt is over its total of {max_total} bytes"
        ));
        dropped.push(slots[i].id.clone());
    }
    dropped
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;

    /// Assemble over files given in memory.
    pub async fn assemble_with(
        settings: &Settings<'_>,
        inputs: &AssemblyInputs,
        overrides: &BaseOverrides,
        instruction_files: &[InstructionFile],
        facts: &EnvFacts,
    ) -> PromptSnapshot {
        assemble_from(settings, inputs, overrides, instruction_files, facts).await
    }
}
