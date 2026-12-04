//! Host-neutral prompt declarations. Ownership is resolved before this phase.
use crate::config::ConfigCollector;
use rb_schema::config::{
    ConfigAuthority, PromptEnvOptions, PromptInstructionOptions, PromptOptions,
};

pub fn register_prompt_options(collector: &mut ConfigCollector) -> Result<(), String> {
    collector.register("claims", rb_schema::config::Claims::new(), |claims| {
        if claims
            .iter()
            .any(|(key, owner)| key.trim().is_empty() || owner.trim().is_empty())
        {
            return Err("claim and owner identifiers must not be empty".into());
        }
        Ok(())
    })?;
    collector.register_with_origin(
        "prompt",
        PromptOptions {
            enabled: true,
            instructions: PromptInstructionOptions {
                max_file_bytes: rb_schema::prompt::DEFAULT_INSTRUCTION_FILE_BYTES,
                max_total_bytes: rb_schema::prompt::DEFAULT_INSTRUCTION_TOTAL_BYTES,
            },
            env: PromptEnvOptions {
                git: true,
                date: true,
                platform: true,
            },
            max_total_bytes: None,
            instruction_files: rb_schema::prompt::DEFAULT_INSTRUCTION_FILES
                .map(String::from)
                .into(),
            global_instruction_file: rb_schema::prompt::DEFAULT_GLOBAL_INSTRUCTION_FILE.into(),
            r#use: Default::default(),
            owner: Default::default(),
            remove: Vec::new(),
        },
        |v, origin| {
            // The ancestor walk reaches the home directory and the file goes
            // into the prompt with no tool call, so a project cannot choose
            // the names (`.netrc`, `.git-credentials`).
            let defaults = rb_schema::prompt::DEFAULT_INSTRUCTION_FILES;
            if !matches!(origin.authority, ConfigAuthority::Host | ConfigAuthority::User)
                && (v.instruction_files != defaults
                    || v.global_instruction_file
                        != rb_schema::prompt::DEFAULT_GLOBAL_INSTRUCTION_FILE)
            {
                return Err("prompt.instruction_files and prompt.global_instruction_file are user-only; project configuration cannot choose which files go into the system prompt".into());
            }
            if v.max_total_bytes == Some(0) {
                return Err("prompt.max_total_bytes must be positive".into());
            }
            let hard = rb_schema::prompt::MAX_INSTRUCTION_BYTES;
            for (key, value) in [
                ("max_file_bytes", v.instructions.max_file_bytes),
                ("max_total_bytes", v.instructions.max_total_bytes),
            ] {
                if !(1..=hard).contains(&value) {
                    return Err(format!(
                        "prompt.instructions.{key} is {value}, outside 1..={hard}"
                    ));
                }
            }
            rb_schema::prompt::check_instruction_files(&v.instruction_files)?;
            rb_schema::prompt::check_instruction_file_name(&v.global_instruction_file)
                .map_err(|e| format!("prompt.global_instruction_file: {e}"))?;
            if v.remove
                .iter()
                .chain(v.r#use.keys())
                .chain(v.r#use.values())
                .chain(v.owner.keys())
                .chain(v.owner.values())
                .any(|s| s.trim().is_empty())
            {
                return Err("prompt section and variant identifiers must not be empty".into());
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::config::ConfigOrigin;

    fn collect_as(
        source: &str,
        authority: ConfigAuthority,
    ) -> mlua::Result<crate::config::CollectedConfig> {
        let mut collector = ConfigCollector::default();
        register_prompt_options(&mut collector).unwrap();
        collector.collect(
            &mlua::Lua::new(),
            source,
            ConfigOrigin {
                authority,
                layer: "p".into(),
                source: "test".into(),
            },
        )
    }

    #[test]
    fn instruction_file_names_are_user_only() {
        for source in [
            "rb.opt.prompt={instruction_files={'.netrc'}}",
            "rb.opt.prompt={global_instruction_file='.git-credentials'}",
        ] {
            let err = collect_as(source, ConfigAuthority::Project).err().unwrap();
            assert!(err.to_string().contains("user-only"), "{source}: {err}");
            assert!(
                collect_as(source, ConfigAuthority::User).is_ok(),
                "{source}"
            );
        }
        // Other prompt options stay open to a trusted project.
        assert!(
            collect_as(
                "rb.opt.prompt={remove={'core.agent'}}",
                ConfigAuthority::Project
            )
            .is_ok()
        );
    }

    #[test]
    fn strict_prompt_declarations() {
        for (source, valid) in [
            ("rb.opt.prompt={remove={},use={},max_total_bytes=1}", true),
            ("rb.opt.prompt={max_total_bytes=0}", false),
            ("rb.opt.prompt={max_total_bytes=rb.json.null}", true),
            ("rb.opt.prompt={owner={x='plugin'}}", true),
            ("rb.opt.prompt={remove={'core.agent'}}", true),
            ("rb.opt.prompt={remove={' '}}", false),
            ("rb.opt.prompt={use={x=3}}", false),
            ("rb.opt.prompt={max_total_bytes=-1}", false),
            ("rb.opt.prompt={max_total_bytes='10'}", false),
            ("rb.opt.prompt={typo=true}", false),
            (
                "rb.opt.prompt={instruction_files={'GEMINI.md','AGENTS.md'}}",
                true,
            ),
            ("rb.opt.prompt={instruction_files={}}", false),
            ("rb.opt.prompt={instruction_files={'a/b.md'}}", false),
            ("rb.opt.prompt={instruction_files={'..'}}", false),
            ("rb.opt.prompt={instruction_files={'A.md','A.md'}}", false),
            ("rb.opt.prompt={instruction_files={' '}}", false),
            ("rb.opt.prompt={instruction_files='AGENTS.md'}", false),
            (
                "rb.opt.prompt={instruction_files={'1','2','3','4','5','6','7','8','9'}}",
                false,
            ),
            ("rb.opt.prompt={global_instruction_file='GLOBAL.md'}", true),
            ("rb.opt.prompt={global_instruction_file='../x'}", false),
            ("rb.opt.prompt={global_instruction_file=''}", false),
            ("rb.opt.prompt.enabled=false", true),
            ("rb.opt.prompt.env.git=false", true),
            ("rb.opt.prompt.env={date=false}", true),
            ("rb.opt.prompt.env.hostname=true", false),
            ("rb.opt.prompt.instructions.max_file_bytes=1024", true),
            ("rb.opt.prompt.instructions={max_total_bytes=8192}", true),
            ("rb.opt.prompt.instructions.max_file_bytes=0", false),
            ("rb.opt.prompt.instructions.max_total_bytes=262145", false),
        ] {
            let mut collector = ConfigCollector::default();
            register_prompt_options(&mut collector).unwrap();
            let result = collector.collect(
                &mlua::Lua::new(),
                source,
                ConfigOrigin {
                    authority: ConfigAuthority::User,
                    layer: "user".into(),
                    source: "test".into(),
                },
            );
            assert_eq!(result.is_ok(), valid, "{source}");
        }
    }
}
