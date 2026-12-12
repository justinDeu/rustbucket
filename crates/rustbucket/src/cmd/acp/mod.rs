//! Agent Client Protocol (v1), one JSON-RPC object per line of stdio.
//! The agent process owns only its connections. RustBucket's existing
//! daemon owns each conversation, the tools and the permission gate.

mod agent;
mod client;
mod mcp;
mod session;

use crate::cli::AcpAction;
use anyhow::{Result, ensure};
use rb_client::daemon::DaemonPaths;
use rb_engine::config::AppConfig;
use serde_json::{Value, json};
use std::io::{BufRead, Read};
use tokio::sync::mpsc;

const MAX_LINE: usize = 8 * 1024 * 1024;

pub async fn run(
    config: &AppConfig,
    paths: &DaemonPaths,
    action: Option<AcpAction>,
    plugins: Vec<std::path::PathBuf>,
) -> Result<()> {
    ensure!(
        action.is_none() || plugins.is_empty(),
        "--mcp-plugin is only valid when serving ACP"
    );
    match action {
        None => agent::serve(config, paths, mcp::Plugins::load(plugins)?).await,
        Some(AcpAction::Client { ask, command }) => {
            client::run(&paths.data_dir, &command, ask).await
        }
    }
}

fn info() -> Value {
    json!({"name":"rustbucket","title":"RustBucket","version":crate::version::BUILD_VERSION})
}

fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn valid_id(id: &Value) -> bool {
    id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 1024)
}

fn frame(message: &Value) -> Result<Vec<u8>> {
    Ok(rb_ipc::encode_frame(message, MAX_LINE)?)
}

// A dedicated reader can stay blocked when a peer stops reading or the
// user interrupts a permission prompt. Tokio's blocking stdin would keep
// the runtime alive on exit.
fn input(limit: usize, once: bool) -> mpsc::Receiver<Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel(2);
    std::thread::spawn(move || {
        let mut reader = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let result = reader
                .by_ref()
                .take(limit as u64 + 1)
                .read_until(b'\n', &mut line);
            if matches!(result, Ok(0)) {
                break;
            }
            let item = result.map_err(Into::into).and_then(|size| {
                ensure!(
                    size <= limit,
                    "input line exceeds the limit of {limit} bytes"
                );
                Ok(line)
            });
            let done = item.is_err();
            if tx.blocking_send(item).is_err() || done || once {
                break;
            }
        }
    });
    rx
}
