//! The built-in tools every session gets.

use crate::Tool;
use crate::edit_file::EditFileTool;
use crate::glob::GlobTool;
use crate::grep::GrepTool;
use crate::read_file::ReadFileTool;
use crate::registry::ToolRegistry;
use crate::shell::ShellTool;
use crate::skills::SkillRoots;
use crate::use_skill::UseSkillTool;
use crate::web_fetch::WebFetchTool;
use crate::write_file::WriteFileTool;
use rb_schema::registry::{Grant, Layer, Origin, RegistryError, Replace};
use std::sync::Arc;

/// Register the built-in tools in `registry` at [`Layer::Builtin`].
/// `skill_roots` is where `use_skill` discovers skills.
pub fn register(registry: &mut ToolRegistry, skill_roots: SkillRoots) -> Result<(), RegistryError> {
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ShellTool::new()),
        Arc::new(ReadFileTool::new()),
        Arc::new(GrepTool::new()),
        Arc::new(GlobTool::new()),
        Arc::new(WriteFileTool::new()),
        Arc::new(EditFileTool::new()),
        Arc::new(UseSkillTool::new(skill_roots)),
        Arc::new(WebFetchTool::new()),
    ];
    for tool in tools {
        let name = tool.descriptor().name.clone();
        registry.register(
            &name,
            tool,
            Origin::new(Layer::Builtin),
            Replace::No,
            Grant::Owner,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtins_register_once_each_in_name_order() {
        let mut registry = ToolRegistry::new();
        register(&mut registry, SkillRoots::default()).expect("register");
        let names: Vec<&str> = registry.iter().map(|(name, _, _)| name).collect();
        assert_eq!(
            names,
            vec![
                "edit_file",
                "glob",
                "grep",
                "read_file",
                "shell",
                "use_skill",
                "web_fetch",
                "write_file",
            ]
        );
        // A second registration of the same tools in the same layer is
        // refused: a built-in is never replaced by accident.
        assert!(register(&mut registry, SkillRoots::default(),).is_err());
    }
}
