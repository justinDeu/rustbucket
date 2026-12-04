//! The default prompt, byte for byte.
//!
//! Prompt caching is a prefix match over the bytes of a request, so a change
//! that moves one byte of the default prompt costs every user a cache write.
//! The golden file was captured from the Rust-only assembly (e85be9e7),
//! before the runtime's `prompt` component took the text over, and every
//! later assembly with the default config must match it. The values that
//! differ between machines (paths, platform, kernel, date) are replaced by
//! placeholders before the comparison. `RB_BLESS_PROMPT=1` rewrites the file.

use super::*;

const GOLDEN: &str = "src/tests/testdata/prompt_golden.txt";

/// Fail the test, naming the prerequisite, when `git` does not run: the
/// golden capture is taken in a git checkout.
fn require_git() {
    let ran = std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ran, "this test needs `git` installed and on PATH");
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Whether a directory above `dir` holds an instruction file: the walk
/// reaches the filesystem root, so such a file would be in the prompt and
/// the capture would not be the machine-independent default.
fn instruction_file_above(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().skip(1).find_map(|up| {
        ["AGENTS.md", "CLAUDE.md"]
            .iter()
            .map(|name| up.join(name))
            .find(|path| path.is_file())
    })
}

/// `systems` as one text: each block with its band position and cache flag,
/// the machine's values replaced by placeholders.
fn normalized(fx: &Fixture, label: &str, system: &[SystemBlock]) -> String {
    let mut out = format!("##### {label}\n");
    for (index, block) in system.iter().enumerate() {
        out.push_str(&format!("===== block {index} cache={}\n", block.cache));
        let text = block
            .text
            .replace(&fx.project.display().to_string(), "{{PROJECT}}")
            .replace(&fx.config_dir.display().to_string(), "{{CONFIG}}");
        let lines: Vec<String> = text
            .split('\n')
            .map(|line| {
                for key in ["Platform", "Architecture", "OS Version", "Today's date"] {
                    if line.starts_with(&format!("{key}: ")) {
                        return format!("{key}: {{{{{}}}}}", key.to_uppercase());
                    }
                }
                line.to_string()
            })
            .collect();
        out.push_str(&lines.join("\n"));
        out.push_str("\n===== end\n");
    }
    out
}

/// A session with the default config: a git checkout on branch `golden`,
/// the user's global instruction file and the project's, a top-level
/// request and a child agent's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_prompt_is_byte_identical_to_the_golden_capture() {
    require_git();
    let fx = Fixture::new(|_, _| Reply::Text).await;
    if let Some(found) = instruction_file_above(&fx.project) {
        panic!(
            "this test needs no instruction file above its directory, which is under {}, \
             and {} is there: the prompt would carry it. Remove it, or point RB_TEST_TMPDIR \
             at a directory with none above it",
            fx.project.display(),
            found.display()
        );
    }
    git(&fx.project, &["init", "-q", "-b", "golden"]);
    git(
        &fx.project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    std::fs::write(fx.config_dir.join("AGENTS.md"), "Global rule: be brief.\n").unwrap();
    std::fs::write(
        fx.project.join("AGENTS.md"),
        "# Project\n\nRun the tests before you commit.\n",
    )
    .unwrap();
    let id = fx.open_session().await;
    fx.send(&id, "hello").await;
    spawn_probe(
        &fx,
        &id,
        rb_agent::agents::AgentPrompt::Text {
            text: "PROBE AGENT PROMPT".to_string(),
        },
    )
    .await;

    let systems = fx.systems();
    assert_eq!(systems.len(), 2, "one top-level request, one child request");
    // The runtime's component made the text, not the built-in fallback.
    let report = fx.app.prompt_report(&id, None).await.unwrap();
    for id in ["core.base.identity", "core.instructions", "core.env"] {
        let owner = &section(&report, id).owner;
        assert_eq!(owner.layer, rb_schema::registry::Layer::Builtin, "{id}");
        assert!(
            owner
                .source
                .as_deref()
                .is_some_and(|s| s.contains("prompt")),
            "{id} is the prompt component's: {owner:?}"
        );
    }
    let actual = format!(
        "{}{}",
        normalized(&fx, "top-level", &systems[0]),
        normalized(&fx, "child", &systems[1])
    );
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(GOLDEN);
    if std::env::var_os("RB_BLESS_PROMPT").is_some() {
        std::fs::write(&path, &actual).unwrap();
    }
    let golden = std::fs::read_to_string(&path).expect("the golden capture");
    if actual != golden {
        let at = actual
            .bytes()
            .zip(golden.bytes())
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(golden.len()));
        panic!(
            "the default prompt differs from {GOLDEN} at byte {at}:\n--- golden\n{}\n--- actual\n{}",
            &golden[at.saturating_sub(200)..(at + 200).min(golden.len())],
            &actual[at.saturating_sub(200)..(at + 200).min(actual.len())],
        );
    }
}

/// Not a check: the time one assembly of the default top-level prompt
/// takes, for comparing two builds. Run with `--ignored --nocapture`. The
/// second figure rewrites the project's instruction file before each run,
/// so no builder's earlier result can be reused.
#[ignore]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn measure_assembly_time() {
    let fx = Fixture::new(|_, _| Reply::Text).await;
    std::fs::write(fx.config_dir.join("AGENTS.md"), "Global rule: be brief.\n").unwrap();
    std::fs::write(fx.project.join("AGENTS.md"), "Run the tests.\n").unwrap();
    let id = fx.open_session().await;
    let runtime = fx.app.get_runtime(&id).await.unwrap();
    let inputs = fx.app.prompt_inputs(&id, None).await.unwrap();
    let shape = rb_schema::prompt::Shape::TopLevel;
    let runs: u32 = std::env::var("RB_PROMPT_RUNS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(200);
    for changing in [false, true] {
        for _ in 0..5 {
            runtime.system_prompt.preview(shape, &inputs).await;
        }
        let mut times = Vec::new();
        for run in 0..runs {
            if changing {
                std::fs::write(fx.project.join("AGENTS.md"), format!("Run {run}.\n")).unwrap();
            }
            let start = std::time::Instant::now();
            runtime.system_prompt.preview(shape, &inputs).await;
            times.push(start.elapsed());
        }
        times.sort();
        let mean = times.iter().sum::<std::time::Duration>() / runs;
        eprintln!(
            "assembly over {runs} runs{}: mean {:?}, median {:?}, p90 {:?}",
            if changing { ", files changing" } else { "" },
            mean,
            times[times.len() / 2],
            times[times.len() * 9 / 10]
        );
    }
}
