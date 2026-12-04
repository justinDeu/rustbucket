//! The runtime's `prompt` component in a session: the user replaces and
//! removes its sections, its options shape the instruction files and the
//! environment block, turning it off falls back to the built-in copy, and
//! it writes the compaction prompt.

use super::*;

/// The role band of the session's first request, after one turn.
async fn first_request(fx: &Fixture) -> (String, Vec<SystemBlock>) {
    let id = fx.open_session().await;
    fx.send(&id, "hello").await;
    let system = fx.systems().remove(0);
    (id, system)
}

/// `rb.opt.prompt.remove` takes `core.base.delegating` out and leaves every
/// other byte of the base prompt as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_core_section_through_the_options_takes_out_that_section_only() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.init_lua("rb.opt.prompt.remove = { \"core.base.delegating\" }\n");
    let (id, system) = first_request(&fx).await;
    let delegating = rb_agent::prompt::builtin_text("core.base.delegating").unwrap();
    assert!(delegating.starts_with("# Delegating"));
    let expected =
        rb_agent::prompt::default_system_prompt().replace(&format!("{delegating}\n\n"), "");
    assert!(system[0].text.starts_with(&expected), "{}", system[0].text);
    assert!(!system[0].text.contains("# Delegating"));
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(
        section(&report, "core.base.delegating").omitted.as_deref(),
        Some("removed by user")
    );
}

/// The user's `rb.prompt.replace` puts their text in place of the
/// component's, in the same place, and the report names the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_lua_replaces_the_identity_section() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.init_lua("rb.prompt.replace(\"core.base.identity\", { text = \"You are Probe.\" })\n");
    let (id, system) = first_request(&fx).await;
    let identity = rb_agent::prompt::builtin_text("core.base.identity").unwrap();
    let rest = rb_agent::prompt::default_system_prompt()
        .strip_prefix(&identity)
        .unwrap()
        .to_string();
    assert!(
        system[0].text.starts_with(&format!("You are Probe.{rest}")),
        "{}",
        system[0].text
    );
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    let found = section(&report, "core.base.identity");
    assert_eq!(found.owner.layer, rb_schema::registry::Layer::User);
    assert_eq!(
        found.replaced.as_ref().unwrap().layer,
        rb_schema::registry::Layer::Builtin
    );
}

/// With the component off the prompt is the built-in copy, the same bytes
/// the component makes, and the load says so as an error. The model never
/// gets an empty prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_component_off_the_built_in_copy_stands_in_with_an_error() {
    let on = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(on.project.join("AGENTS.md"), "Project rule.").unwrap();
    let (_, with) = first_request(&on).await;

    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.project.join("AGENTS.md"), "Project rule.").unwrap();
    fx.init_lua("rb.opt.prompt.enabled = false\nrb.commands.disable(\"compact\")\n");
    let (id, without) = first_request(&fx).await;
    assert_eq!(without.len(), 3, "role, context and env");
    assert_eq!(without[0].text, with[0].text);
    assert_eq!(
        without[1]
            .text
            .replace(&fx.project.display().to_string(), "P"),
        with[1].text.replace(&on.project.display().to_string(), "P")
    );
    assert!(without[2].text.starts_with("<env>\nWorking directory: "));

    let runtime = fx.app.get_runtime(&id).await.unwrap();
    let errors: Vec<String> = runtime
        .plugins
        .set
        .all_diagnostics()
        .into_iter()
        .filter(|d| d.is_error())
        .map(|d| d.message.clone())
        .collect();
    assert!(
        errors.iter().any(|m| m.contains("built-in copy")),
        "{errors:?}"
    );
    // Switching off a /compact the component-off session lacks is no
    // error: it says so quietly.
    assert!(!errors.iter().any(|m| m.contains("compact")), "{errors:?}");
    let infos: Vec<String> = runtime
        .plugins
        .set
        .all_diagnostics()
        .into_iter()
        .filter(|d| d.severity == rb_schema::plugin::Severity::Info)
        .map(|d| d.message.clone())
        .collect();
    assert!(
        infos
            .iter()
            .any(|m| m.contains("\"compact\", so nothing is switched off")),
        "{infos:?}"
    );
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    assert_eq!(section(&report, "core.base.identity").owner.source, None);
}

/// `rb.opt.prompt.instructions` caps what the walk keeps of a file, and the
/// component says the text is cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instruction_caps_cut_a_file_and_say_so() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.project.join("AGENTS.md"), "0123456789abcdef").unwrap();
    fx.init_lua("rb.opt.prompt.instructions = { max_file_bytes = 10 }\n");
    let (_, system) = first_request(&fx).await;
    assert!(
        system[1].text.contains(
            "0123456789\n[truncated: showing the first 10 of 16 bytes. Read the file for the rest.]"
        ),
        "{}",
        system[1].text
    );
}

/// `rb.opt.prompt.env` leaves out the facts that are off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_env_options_leave_out_what_is_off() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.init_lua("rb.opt.prompt.env = { git = false, date = false }\n");
    let (_, system) = first_request(&fx).await;
    let env = &system.last().unwrap().text;
    assert!(env.contains("Platform: "), "{env}");
    assert!(!env.contains("Is git repo"), "{env}");
    assert!(!env.contains("Today's date"), "{env}");

    let fx = Fixture::new(|_, _| Reply::Text).await;
    fx.init_lua("rb.opt.prompt.env.platform = false\n");
    let (_, system) = first_request(&fx).await;
    let env = &system.last().unwrap().text;
    assert!(
        !env.contains("Platform: ") && !env.contains("OS Version"),
        "{env}"
    );
    assert!(
        env.contains("Is git repo: ") && env.contains("Today's date: "),
        "{env}"
    );
}

/// The component writes the compaction prompt: its default, or the
/// user's `COMPACT.md`, which it reads through `ctx.read_file`, and the
/// user's replacement of `core.compact` over both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_component_writes_the_compaction_prompt() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    let id = fx.open_session().await;
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    let prompt = |runtime: Arc<SessionRuntime>| {
        let config = fx.config_dir.clone();
        let project = fx.project.clone();
        async move {
            rb_agent::prompt::compaction_prompt(
                Some(&runtime.system_prompt),
                Some(&config),
                &project,
                true,
            )
            .await
        }
    };
    assert_eq!(
        prompt(runtime.clone()).await,
        rb_agent::prompt::builtin_text("core.compact").unwrap()
    );
    std::fs::write(fx.config_dir.join("COMPACT.md"), "Summarize in haiku.\n").unwrap();
    assert_eq!(prompt(runtime).await, "Summarize in haiku.");

    fx.init_lua("rb.prompt.replace(\"core.compact\", { text = \"Mine.\" })\n");
    let id = fx.open_session().await;
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    assert_eq!(prompt(runtime).await, "Mine.");
}

/// The component's rendering of cut instruction files is byte for byte the
/// built-in copy's, for a file cut short and for one the total left empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cut_instruction_files_read_the_same_with_the_component_and_without() {
    for total in [10, 15] {
        let mut texts = Vec::new();
        for enabled in [true, false] {
            let fx = Fixture::new(|_, _| Reply::Text).await;
            std::fs::write(fx.config_dir.join("AGENTS.md"), "global rule, rather long").unwrap();
            std::fs::write(fx.project.join("AGENTS.md"), "0123456789abcdef").unwrap();
            fx.init_lua(&format!(
                "rb.opt.prompt.enabled = {enabled}\n\
                 rb.opt.prompt.instructions = {{ max_file_bytes = 10, max_total_bytes = {total} }}\n"
            ));
            let (_, system) = first_request(&fx).await;
            let root = fx.config_dir.parent().unwrap().display().to_string();
            texts.push(system[1].text.replace(&root, "ROOT"));
        }
        assert_eq!(texts[0], texts[1], "total {total}");
        let cut = if total == 10 {
            "[omitted: "
        } else {
            "[truncated: showing the first 5 of 24"
        };
        assert!(texts[0].contains(cut), "{}", texts[0]);
    }
}
