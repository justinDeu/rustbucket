//! A per-turn, read-only tool for a vision model. No path or URL input.
use crate::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolImage, ToolOutput,
    ToolPermissionSpec,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Preview {
    descriptor: ToolDescriptor,
    passes: AtomicUsize,
}

pub fn preview_tool() -> Arc<dyn Tool> {
    Arc::new(Preview {
        passes: AtomicUsize::new(0),
        descriptor: ToolDescriptor {
            name: "preview_excalidraw".into(),
            description: concat!(
                "Render a draft Excalidraw scene locally and return the PNG for visual review. ",
                "Check every label and arrow at inline size. Correct defects and preview the changed scene again. ",
                "Three calls per turn. Drafts remain in tool history."
            ).into(),
            input_schema: serde_json::json!({
                "type":"object",
                "required":["scene"],
                "properties":{"scene":{"type":"string","description":"Complete Excalidraw JSON document"}},
                "additionalProperties":false
            }),
            category: ToolCategory::Read,
            permission: ToolPermissionSpec { category: ToolCategory::Read, params: vec![] },
            concurrency: Concurrency::Exclusive,
        },
    })
}

#[async_trait::async_trait]
impl Tool for Preview {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let pass = self.passes.fetch_add(1, Ordering::Relaxed) + 1;
        if pass > 3 {
            return ToolOutput::error("Preview limit reached. Finish the diagram.");
        }
        let Some(scene) = input["scene"].as_str() else {
            return ToolOutput::error("Expected scene JSON as text");
        };
        use crate::exec::{ExecOutcome, ExecPurpose, ProcessSpec, StdinSpec};
        if scene.len() > rb_diagrams::MAX_SOURCE {
            return ToolOutput::error("Diagram exceeds 256 KiB");
        }
        let Ok(binary) = rb_diagrams::worker_path() else {
            return ToolOutput::error("Diagram renderer unavailable");
        };
        let spec = ProcessSpec::new(binary, &ctx.cwd, ExecPurpose::Helper)
            .args(["render-diagram", "excalidraw", "preview"])
            .stdin(StdinSpec::Bytes(scene.as_bytes().to_vec()))
            .timeout(std::time::Duration::from_secs(15))
            .max_output_bytes(rb_diagrams::MAX_OUTPUT);
        let data = match ctx.exec.capture(spec, ctx.cancel.as_ref()).await {
            Ok(ExecOutcome::Completed(output))
                if output.exit.success() && !output.stdout.truncated =>
            {
                output.stdout.bytes
            }
            Err(e) => return ToolOutput::error(e.to_string()),
            _ => return ToolOutput::error("Diagram preview interrupted or exceeded its limits"),
        };
        if let Some(error) = data.strip_prefix(b"error: ") {
            return ToolOutput::error(String::from_utf8_lossy(error).into_owned());
        }
        let Some(end) = data.iter().position(|b| *b == b'\n') else {
            return ToolOutput::error("Missing diagram preview report");
        };
        let report = String::from_utf8_lossy(&data[..end]);
        let png = &data[end + 1..];
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return ToolOutput::error("The diagram renderer returned no PNG");
        }
        let next = if pass < 3 {
            "Correct any defects and preview the revision before publishing."
        } else {
            "No previews remain. Use the best inspected scene or explain unresolved defects."
        };
        let mut out = ToolOutput::ok(format!(
            "Draft {pass} of 3 at inline size. {report}Inspect every label and arrow in the PNG. {next}"
        ));
        out.images.push(ToolImage {
            name: Some("Diagram preview".into()),
            media_type: "image/png".into(),
            data: png.to_vec(),
        });
        out
    }
}
