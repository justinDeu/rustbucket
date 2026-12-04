//! Turning a [`ServerSpec`] into a channel to talk over: a started process,
//! or an HTTP endpoint with its headers.
//!
//! [`Launcher`] is a seam: tests hand back an in-memory stream to a server
//! running in the same process, and a host can start servers elsewhere.

use super::process::{ServerProcess, StderrTail};
use crate::config::{OAuthSpec, ServerSpec, TransportSpec};
use async_trait::async_trait;
use rb_tools::exec::{Exec, ExecError, ExecOutcome, ExecPurpose, ProcessSpec, StdinSpec};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

/// How long a `headersHelper` command may run.
const HEADERS_HELPER_LIMIT: Duration = Duration::from_secs(10);

/// What a launch needs besides the entry.
pub struct LaunchContext {
    /// Where a stdio server runs when its entry names no `cwd`.
    pub project_dir: PathBuf,
    /// Set in every stdio server's environment: `RUSTBUCKET_PROJECT_DIR`,
    /// `RUSTBUCKET_SESSION_ID`.
    pub env: BTreeMap<String, String>,
    /// Where processes start: stdio servers and `headersHelper` commands.
    pub exec: Exec,
    /// Where the server's stderr goes.
    pub stderr: Arc<StderrTail>,
}

/// A way to talk to a server.
pub enum Channel {
    /// JSON-RPC lines over a byte stream: a child's stdout and stdin, or an
    /// in-memory pipe.
    Stream {
        read: Box<dyn AsyncRead + Send + Unpin>,
        write: Box<dyn AsyncWrite + Send + Unpin>,
        /// The process behind the stream, when there is one.
        process: Option<Arc<ServerProcess>>,
    },
    /// Streamable HTTP.
    Http(HttpTarget),
}

/// A remote server, ready to connect.
#[derive(Clone)]
pub struct HttpTarget {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub oauth: Option<OAuthSpec>,
}

#[async_trait]
pub trait Launcher: Send + Sync {
    async fn launch(&self, spec: &ServerSpec, ctx: &LaunchContext) -> Result<Channel, String>;
}

/// Starts stdio servers as child processes and reaches remote ones over
/// HTTP.
pub struct DefaultLauncher;

#[async_trait]
impl Launcher for DefaultLauncher {
    async fn launch(&self, spec: &ServerSpec, ctx: &LaunchContext) -> Result<Channel, String> {
        match &spec.transport {
            TransportSpec::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let mut full_env = ctx.env.clone();
                full_env.extend(env.clone());
                let cwd = match cwd {
                    Some(dir) => {
                        let dir = PathBuf::from(dir);
                        if dir.is_absolute() {
                            dir
                        } else {
                            ctx.project_dir.join(dir)
                        }
                    }
                    None => ctx.project_dir.clone(),
                };
                let mut spec = ProcessSpec::new(command, cwd, ExecPurpose::McpServer)
                    .args(args)
                    .stdin(StdinSpec::Piped);
                spec.env.set.extend(
                    full_env
                        .into_iter()
                        .map(|(name, value)| (name.into(), value.into())),
                );
                let started = ServerProcess::spawn(&ctx.exec, spec, ctx.stderr.clone())
                    .await
                    .map_err(|e| match e {
                        ExecError::Spawn { source, .. } => {
                            format!("could not start {command}: {source}")
                        }
                        other => format!("could not start {command}: {other}"),
                    })?;
                Ok(Channel::Stream {
                    read: Box::new(started.stdout),
                    write: Box::new(started.stdin),
                    process: Some(started.process),
                })
            }
            TransportSpec::Http {
                url,
                headers,
                headers_helper,
                oauth,
            } => {
                let mut headers = headers.clone();
                if let Some(helper) = headers_helper {
                    headers.extend(run_headers_helper(&ctx.exec, helper, &ctx.project_dir).await?);
                }
                Ok(Channel::Http(HttpTarget {
                    url: url.clone(),
                    headers,
                    oauth: oauth.clone(),
                }))
            }
            TransportSpec::Unsupported { kind, .. } => Err(match kind.as_str() {
                "sse" => "the HTTP+SSE transport is deprecated and rustbucket does not speak it; \
                          use the server's streamable HTTP endpoint or a stdio bridge"
                    .to_string(),
                other => format!("rustbucket cannot reach a \"{other}\" server"),
            }),
        }
    }
}

/// Run a `headersHelper` command and read the JSON object of headers it
/// prints.
pub async fn run_headers_helper(
    exec: &Exec,
    command: &str,
    cwd: &std::path::Path,
) -> Result<BTreeMap<String, String>, String> {
    let spec = ProcessSpec::new("sh", cwd, ExecPurpose::Helper)
        .args(["-c", command])
        .timeout(HEADERS_HELPER_LIMIT);
    let capture = match exec
        .capture(spec, None)
        .await
        .map_err(|_| "headersHelper could not run".to_string())?
    {
        ExecOutcome::Completed(capture) => capture,
        ExecOutcome::TimedOut(_) | ExecOutcome::Cancelled(_) => {
            return Err("headersHelper took longer than 10 s".to_string());
        }
    };
    if !capture.exit.success() {
        // Stderr may contain credentials even when no header object was returned.
        return Err(format!("headersHelper failed ({})", capture.exit));
    }
    let value: serde_json::Value = serde_json::from_slice(&capture.stdout.bytes)
        .map_err(|_| "headersHelper did not print a JSON object".to_string())?;
    let object = value
        .as_object()
        .ok_or("headersHelper did not print a JSON object")?;
    Ok(object
        .iter()
        .filter_map(|(name, value)| value.as_str().map(|v| (name.clone(), v.to_string())))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_testing::TestDir;

    #[tokio::test]
    async fn a_headers_helper_prints_headers() {
        let dir = TestDir::new();
        let exec = Exec::local();
        let headers = run_headers_helper(
            &exec,
            r#"echo '{"Authorization": "Bearer x", "N": 1}'"#,
            &dir,
        )
        .await
        .unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers["Authorization"], "Bearer x");
        let err = run_headers_helper(&exec, "echo not json", &dir)
            .await
            .unwrap_err();
        assert!(err.contains("JSON object"), "{err}");
        let err = run_headers_helper(&exec, "exit 3", &dir).await.unwrap_err();
        assert!(err.contains("failed"), "{err}");
    }
}
