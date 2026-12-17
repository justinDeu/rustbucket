//! The provider request for the next model call.

use crate::agents::AgentDefinition;
use crate::context::ContextPolicy;
use crate::images::{self, ImageIngest, ImagePolicy};
use crate::prompt::{AssemblyInputs, SessionPrompt, agent_input, record_fresh};
use crate::session::SessionRecord;
use rb_providers::{ProviderMessage, ProviderRequest, SystemBlock};
use rb_tools::ToolSet;
use std::path::Path;

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_request(
    session: &mut SessionRecord,
    tools: &ToolSet,
    cwd: &Path,
    provider: &str,
    model: &str,
    active_agent: Option<&AgentDefinition>,
    system_prompt: &SessionPrompt,
    context: &dyn ContextPolicy,
    visible_tools: Option<&[String]>,
) -> ProviderRequest {
    // A child agent runs under its definition's own prompt, and so does a
    // top-level session that runs as an agent, in place of the base prompt.
    let inputs = AssemblyInputs {
        cwd: cwd.to_path_buf(),
        agent: active_agent.map(agent_input),
        provider: provider.to_string(),
        model: model.to_string(),
    };
    // Assembled once per session and replayed unchanged, so the prefix the
    // provider caches stays byte-identical across requests. A fresh
    // assembly goes into the record, so a resume replays it.
    let system: Vec<SystemBlock> = system_prompt.system_blocks(&inputs).await;
    record_fresh(system_prompt, session);

    // From the latest compaction boundary on, with its summary in front,
    // when the policy compacts.
    let messages: Vec<ProviderMessage> = context.request_messages(&session.messages);

    // The set is sorted by name, so the list stays stable for the provider's
    // cache.
    let tool_descriptors: Vec<_> = tools
        .iter()
        .map(|(_, t)| t.descriptor().clone())
        .filter(|d| match visible_tools {
            None => true,
            Some(allowed) => allowed.iter().any(|a| a == &d.name),
        })
        // Only the session the user talks to can ask them to approve a plan.
        .filter(|d| active_agent.is_none() || d.name != "exit_plan")
        .collect();

    // An agent definition's own output limit and temperature apply as
    // written. Everything else gets the per-model limit, which the caller
    // resolves (see `ModelParams::output_limit`).
    let (max_tokens, temperature) = match active_agent {
        Some(agent) => (agent.model.max_tokens, agent.model.temperature),
        None => (None, None),
    };

    ProviderRequest {
        model: model.to_string(),
        system,
        messages,
        tools: tool_descriptors,
        max_tokens,
        temperature,
        // A child agent has a session of its own, so its requests share a
        // cache entry with each other and not with its parent's.
        session_id: Some(session.id.clone()),
        // The caller resolves the effort; see `effective_reasoning_effort`.
        ..Default::default()
    }
}

/// Make the request's images something the model can take: placeholders for
/// what it cannot read or what is over the provider's limit, then the bytes
/// of the rest. Reading a blob blocks, so it runs off the async threads.
pub(super) async fn prepare_images(
    request: &mut ProviderRequest,
    policy: &ImagePolicy,
    ingest: Option<&ImageIngest>,
) {
    images::prepare_messages(&mut request.messages, policy);
    let refs = images::image_refs(&request.messages);
    let Some(ingest) = ingest.filter(|_| !refs.is_empty()) else {
        return;
    };
    let store = ingest.store.clone();
    let loaded = tokio::task::spawn_blocking(move || images::load_bytes(&refs, &store)).await;
    match loaded {
        Ok(bytes) => request.images = bytes,
        Err(e) => tracing::warn!("reading the images of a request failed: {e}"),
    }
}

pub(super) fn diagram_instructions(caps: rb_schema::diagrams::Diagrams, review: bool) -> String {
    use rb_schema::diagrams::Display;
    let mut lines = vec![
        "When a diagram helps, introduce it briefly and explain the takeaway below it. Use only the available inline formats unless explicitly asked for source or files.",
    ];
    if caps.tmux_blocked && caps.display != Display::Graphics {
        lines.push("Inline graphics are blocked by tmux passthrough being off. Use the available text formats. If asked about enabling graphics, explain how to run `tmux set -p allow-passthrough on` and restart Rustbucket. Do not change tmux settings on your own.");
    }
    lines.push(match (caps.mermaid, caps.display) {
        (false, _) => "Mermaid unavailable.",
        (true, Display::Graphics) => "Mermaid graphics available. Use fenced mermaid for processes, sequences, states or architecture. Prefer a compact landscape layout with short labels. Break dense flows into smaller diagrams.",
        (true, Display::Unicode) => "Mermaid Unicode available. Use compact fenced mermaid flowcharts, sequences, states or classes with short labels.",
        (true, Display::Ascii) => "Mermaid ASCII available. Use compact fenced mermaid flowcharts or sequences with short ASCII labels.",
    });
    if caps.scenes() {
        lines.push("Excalidraw graphics available. For custom drawings use one fenced excalidraw block with a complete version 2 JSON scene, positioned elements, unique IDs and explicit labels. Design for a roughly 2:1 inline view. Fill the canvas with a few large shapes and short labels, with font sizes around 3% of the drawing width. Give each label a separate text element. Its x,y are the top left. For centered text use textAlign=center, an inset box the width of the shape minus padding, and y = shape center minus half the text height. Leave containerId null unless the shape also lists the text in boundElements.");
        if review && caps.review {
            lines.push("Before publishing any Excalidraw scene, call preview_excalidraw. Look at the actual PNG. Trace each arrow and read each label against its intended shape. Check for missing, off-center, tiny or overlapping text, stray marks and clipping. Fix defects and preview the revised scene again, up to three previews per turn. Publish the best inspected JSON unchanged, showing only the final scene. If no usable preview is possible, explain the limitation.");
        }
    } else {
        lines.push("Excalidraw unavailable. Do not offer inline drawings in this format.");
    }
    lines.join("\n")
}

#[cfg(test)]
mod diagram_tests {
    use super::diagram_instructions;
    use rb_schema::diagrams::{Diagrams, Display};

    #[test]
    fn prompt_follows_the_actual_terminal_and_review_tool() {
        let mut caps = Diagrams {
            display: Display::Unicode,
            mermaid: true,
            excalidraw: true,
            review: true,
            tmux_blocked: false,
        };
        assert_eq!(
            diagram_instructions(caps, true),
            "When a diagram helps, introduce it briefly and explain the takeaway below it. Use only the available inline formats unless explicitly asked for source or files.\nMermaid Unicode available. Use compact fenced mermaid flowcharts, sequences, states or classes with short labels.\nExcalidraw unavailable. Do not offer inline drawings in this format."
        );
        caps.tmux_blocked = true;
        assert!(diagram_instructions(caps, true).contains("allow-passthrough on"));
        caps.tmux_blocked = false;
        caps.display = Display::Graphics;
        assert!(diagram_instructions(caps, true).contains("three previews"));
        assert!(!diagram_instructions(caps, false).contains("three previews"));
        caps.excalidraw = false;
        caps.mermaid = false;
        assert!(
            diagram_instructions(caps, true)
                .contains("Mermaid unavailable.\nExcalidraw unavailable.")
        );
    }
}
