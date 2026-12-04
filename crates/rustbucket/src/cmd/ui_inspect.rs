//! Private stdio fixture protocol, dispatched before user config or daemon discovery.
use anyhow::Result;
use rb_tui::runtime::fixture::{FixtureRequest, FixtureUi};
use std::io::{BufRead, Read, Write};
use std::path::Path;

pub async fn run(width: u16, height: u16, config_dir: Option<&Path>) -> Result<()> {
    let mut fixture = if let Some(dir) = config_dir {
        FixtureUi::from_config_dir(crate::bundle::FILES, (width, height), dir)?
    } else {
        FixtureUi::new(crate::bundle::FILES, (width, height), None)?
    };
    // A config that errs is a diagnostic in the real UI: the frames render
    // as they would there. The errors print, and the exit code is not zero.
    let errors = fixture.error_diagnostics();
    for error in &errors {
        eprintln!("config error: {error}");
    }
    serve(&mut fixture).await?;
    // Errors raised while rendering or handling input count as well.
    let mut errors = errors;
    for error in fixture.error_diagnostics() {
        if !errors.contains(&error) {
            eprintln!("config error: {error}");
            errors.push(error);
        }
    }
    anyhow::ensure!(
        errors.is_empty(),
        "{} config error(s); the frames above are what the UI shows with them",
        errors.len()
    );
    Ok(())
}

async fn serve(fixture: &mut FixtureUi) -> Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    for _ in 0..2048 {
        let mut line = String::new();
        let bytes = input.by_ref().take(1_048_577).read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        anyhow::ensure!(bytes <= 1_048_576, "fixture request exceeds 1 MiB");
        let result = match serde_json::from_str::<FixtureRequest>(&line) {
            Ok(request) => match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                fixture.apply(request),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => anyhow::bail!("fixture action timed out; runtime closed"),
            },
            Err(error) => Err(error.into()),
        };
        let closed = matches!(result, Ok(None));
        let reply = match result {
            Ok(frame) => serde_json::json!({"ok": true, "frame": frame, "closed": closed}),
            Err(error) => serde_json::json!({"ok": false, "error": format!("{error:#}")}),
        };
        serde_json::to_writer(&mut output, &reply)?;
        writeln!(output)?;
        output.flush()?;
        if closed {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_tui::runtime::fixture::FrameToken;
    fn token(frame: &rb_ipc::ui_inspection::UiFrame) -> FrameToken {
        FrameToken {
            instance_id: frame.instance_id,
            frame_id: frame.frame_id,
            action_id: frame.action_id,
        }
    }
    #[tokio::test]
    async fn fixture_modular_directory() {
        let dir = rb_testing::TestDir::new();
        std::fs::create_dir_all(dir.join("lua/user")).unwrap();
        let init = "require('user.config')";
        std::fs::write(dir.join("init.lua"), init).unwrap();
        std::fs::write(
            dir.join("lua/user/config.lua"),
            r#"
            local helper = require('user.helper')
            rb.opt.ui.panels = { default_hidden = {} }
            rb.opt.ui.statusline = { left = {'fixture'}, right = {} }
            rb.on('turn.start', function() error('session must not run') end)
            rb.providers.register('x', {})
            helper.setup()
        "#,
        )
        .unwrap();
        std::fs::write(
            dir.join("lua/user/helper.lua"),
            r#"
            return { setup = function()
                local label = 'before-ready'
                rb.ui.on('ui.ready', function() label = 'modular-ready' end)
                rb.ui.on('resize', function() label = 'modular-resized' end)
                rb.ui.statusline.segment('fixture', {render=function() return label end})
                rb.ui.keymap.set('insert', '<F6>', 'mode.normal_enter')
            end }
        "#,
        )
        .unwrap();
        let mut ui = FixtureUi::from_config_dir(crate::bundle::FILES, (80, 24), &dir).unwrap();
        let first = ui.apply(FixtureRequest::Frame {}).await.unwrap().unwrap();
        let text = |frame: &rb_ipc::ui_inspection::UiFrame| {
            frame
                .cells
                .iter()
                .map(|c| c.symbol.as_str())
                .collect::<String>()
        };
        assert!(text(&first).contains("modular-ready"), "{}", text(&first));
        let resized = ui
            .apply(FixtureRequest::Resize {
                expected: token(&first),
                width: 70,
                height: 20,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(text(&resized).contains("modular-resized"));
        assert!(
            ui.apply(FixtureRequest::Resize {
                expected: token(&first),
                width: 70,
                height: 20
            })
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(dir.join("init.lua")).unwrap(), init);
        let changed = ui
            .apply(FixtureRequest::Key {
                expected: token(&resized),
                key: "f6".into(),
                ctrl: false,
                alt: false,
                shift: false,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed.state.mode, "normal");
        for source in [
            "require('missing')",
            "require('../escape')",
            "rb.opt.ui.mouse = { typo=true }",
            "this is invalid lua",
        ] {
            std::fs::write(dir.join("init.lua"), source).unwrap();
            let mut ui = FixtureUi::from_config_dir(crate::bundle::FILES, (80, 24), &dir)
                .unwrap_or_else(|e| panic!("{source}: {e:#}"));
            assert!(!ui.error_diagnostics().is_empty(), "{source}");
            // The frame renders, as it does in the real UI.
            assert!(
                ui.apply(FixtureRequest::Frame {}).await.unwrap().is_some(),
                "{source}"
            );
        }
    }

    #[tokio::test]
    async fn fixture_rejects_unsupported_sources() {
        let dir = rb_testing::TestDir::new();
        assert!(
            FixtureUi::from_config_dir(crate::bundle::FILES, (80, 24), &dir.join("missing"))
                .is_err()
        );
        std::os::unix::fs::symlink("outside", dir.join("helper.lua")).unwrap();
        let error = FixtureUi::from_config_dir(crate::bundle::FILES, (80, 24), &dir)
            .err()
            .unwrap();
        assert!(error.to_string().contains("symlinks"));
        std::fs::remove_file(dir.join("helper.lua")).unwrap();
        std::fs::create_dir(dir.join("plugins")).unwrap();
        let error = FixtureUi::from_config_dir(crate::bundle::FILES, (80, 24), &dir)
            .err()
            .unwrap();
        assert!(error.to_string().contains("plugins/"));
    }

    #[tokio::test]
    async fn fixture_barriers_caps_and_close() {
        let mut ui = FixtureUi::new(crate::bundle::FILES, (80, 24), None).unwrap();
        let first = ui.apply(FixtureRequest::Frame {}).await.unwrap().unwrap();
        assert_eq!(first.cells.len(), 80 * 24);
        assert!(first.regions.iter().any(|r| r.id == "transcript"));
        let again = ui.apply(FixtureRequest::Frame {}).await.unwrap().unwrap();
        assert_eq!(first.frame_id, again.frame_id);
        let mut wrong = token(&first);
        wrong.instance_id += 1;
        assert!(
            ui.apply(FixtureRequest::Paste {
                expected: wrong,
                text: "no".into()
            })
            .await
            .is_err()
        );
        let pasted = ui
            .apply(FixtureRequest::Paste {
                expected: token(&first),
                text: "界 hello".into(),
            })
            .await
            .unwrap()
            .unwrap();
        let submitted = ui
            .apply(FixtureRequest::Key {
                expected: token(&pasted),
                key: "enter".into(),
                ctrl: false,
                alt: false,
                shift: false,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(
            ui.apply(FixtureRequest::Key {
                expected: token(&pasted),
                key: "enter".into(),
                ctrl: false,
                alt: false,
                shift: false
            })
            .await
            .is_err()
        );
        assert!(
            ui.apply(FixtureRequest::Resize {
                expected: token(&submitted),
                width: 501,
                height: 1
            })
            .await
            .is_err()
        );
        let resized = ui
            .apply(FixtureRequest::Resize {
                expected: token(&submitted),
                width: 40,
                height: 12,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resized.cells.len(), 480);
        assert!(
            resized
                .regions
                .iter()
                .all(|r| r.x + r.width <= 40 && r.y + r.height <= 12)
        );
        assert!(
            serde_json::from_str::<FixtureRequest>(r#"{"op":"frame","target":"live"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<FixtureRequest>(r#"{"op":"eval","source":"return 1"}"#).is_err()
        );
        assert!(
            ui.apply(FixtureRequest::Close {
                expected: token(&resized)
            })
            .await
            .unwrap()
            .is_none()
        );
        assert!(ui.apply(FixtureRequest::Frame {}).await.is_err());
    }
}
