//! `rustbucket plugin grants` and `rustbucket plugin grants --forget PLUGIN`: the grants you decided for
//! plugins, from `state.json` in the data dir. No daemon is needed. A
//! running daemon reads the file again at the next session open or
//! `/reload`.

use crate::cli::GrantsArgs;
use anyhow::{Context, Result};
use rb_engine::config::AppConfig;
use rb_engine::config::grants::GrantStore;

pub fn run(config: &AppConfig, args: &GrantsArgs) -> Result<()> {
    // These run with no daemon, possibly before the first start of this build.
    // They copy only the records they show and change.
    rb_engine::config::migrate::move_old_files_in(
        &config.paths,
        rb_engine::config::migrate::Scope::TrustAndGrants,
    );
    let store = GrantStore::at(&config.paths.state_path);
    match &args.forget {
        Some(plugin) => {
            let gone = store
                .forget(plugin)
                .with_context(|| format!("cannot write {}", config.paths.state_path.display()))?;
            if gone == 0 {
                println!("no grants were recorded for {plugin}");
            } else {
                println!(
                    "forgot the grants of {plugin}: the next session that loads it asks again"
                );
            }
        }
        None => print!("{}", listing(&store)),
    }
    Ok(())
}

/// Each plugin with its decisions, one line each.
fn listing(store: &GrantStore) -> String {
    let plugins = store.list();
    if plugins.is_empty() {
        return "no grants decided\n".to_string();
    }
    let mut out = String::new();
    for (root, plugin) in plugins {
        out.push_str(&format!("{}\t{root}\n", plugin.name));
        for record in plugin.grants {
            let what = match &record.id {
                Some(id) => format!("{} {id}", record.grant.key()),
                None => record.grant.key().to_string(),
            };
            let verdict = if record.approved {
                "approved"
            } else {
                "refused"
            };
            out.push_str(&format!(
                "  {what}\t{verdict}\t{}\t{}\n",
                record.version, record.at
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_engine::config::grants::GrantRecord;
    use rb_schema::plugin::GrantKind;

    #[test]
    fn the_listing_names_each_plugin_and_decision() {
        let dir = rb_testing::TestDir::new();
        let store = GrantStore::at(dir.path().join("state.json"));
        assert_eq!(listing(&store), "no grants decided\n");
        let record = |grant, id: Option<&str>, approved| GrantRecord {
            grant,
            id: id.map(str::to_string),
            approved,
            manifest_hash: "m".to_string(),
            version: "1.2.0".to_string(),
            file_hash: None,
            text: None,
            at: "2026-10-05T12:00:00.000Z".to_string(),
        };
        store
            .record(
                "/u/plugins/fetch",
                "fetch",
                vec![
                    record(GrantKind::ToolReplace, Some("web_fetch"), true),
                    record(GrantKind::Wake, None, false),
                ],
            )
            .unwrap();
        assert_eq!(
            listing(&store),
            "fetch\t/u/plugins/fetch\n  tool_replace web_fetch\tapproved\t1.2.0\t2026-10-05T12:00:00.000Z\n  wake\trefused\t1.2.0\t2026-10-05T12:00:00.000Z\n"
        );
    }
}
